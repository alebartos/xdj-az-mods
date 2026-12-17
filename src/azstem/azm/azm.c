/* SPDX-License-Identifier: GPL-3.0-only
 * AZM v1 deck engine. See azm.h and docs/FORMAT-AZM-v1.md (sections 4-7 are implemented here).
 */
#include "azm.h"

#include <math.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "LzmaDec.h"
#ifdef malloc
void *azm_test_malloc(size_t);
void *azm_test_calloc(size_t, size_t);
#endif
#include "pffft.h"

#define SR 44100
#define NFFT 2048
#define NBINS (NFFT / 2 + 1)
#define D_HOP 512
#define HALF (NFFT / 2)
#define MASK_HOP 882
#define BASS_DEC 42
#define UP_TAPS (2 * 10 * BASS_DEC + 1)
#define UP_DELAY ((UP_TAPS - 1) / 2)
#define WAVE_BUCKETS 65536
#define CHUNK 8192 /* output samples per internal pass */
#ifndef M_PI
#define M_PI 3.14159265358979323846
#endif
#define OLA_NORM 1.5f /* sum of squared periodic Hann at 75 % overlap */
#define NCACHE 512    /* processed frames kept per deck (8 MB, ~5.9 s): a loop up to that length plays from the cache, so its restart does not recompute frames on the real-time thread; must exceed frames per CHUNK */
#define XF 1024       /* crossfade on any gain change, 23 ms (no clicks on stem toggles) */
#define NOUT 3        /* crossfade state per output: 0 normal, 1 split stem, 2 split rest */

/* ------------------------------------------------------------------ small helpers */
static uint32_t rd16(const uint8_t *p) { return (uint32_t)p[0] | ((uint32_t)p[1] << 8); }
static uint32_t rd32(const uint8_t *p) { return rd16(p) | (rd16(p + 2) << 16); }
static uint64_t rd64(const uint8_t *p) { return (uint64_t)rd32(p) | ((uint64_t)rd32(p + 4) << 32); }

static uint32_t crc_table[256];
static void crc_init(void) {
    if (crc_table[1]) return;
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) c = (c & 1) ? 0xEDB88320u ^ (c >> 1) : c >> 1;
        crc_table[i] = c;
    }
}
static uint32_t crc32_buf(const uint8_t *p, size_t n) {
    uint32_t c = 0xFFFFFFFFu;
    for (size_t i = 0; i < n; i++) c = crc_table[(c ^ p[i]) & 0xFF] ^ (c >> 8);
    return c ^ 0xFFFFFFFFu;
}

static float half_to_float(uint16_t h) {
    uint32_t s = (uint32_t)(h & 0x8000) << 16, e = (h >> 10) & 0x1F, m = h & 0x3FF, f;
    if (e == 0) {
        if (m == 0) f = s;
        else { /* subnormal */
            float v = ldexpf((float)m, -24);
            return s ? -v : v;
        }
    } else if (e == 31) f = s | 0x7F800000u | (m << 13);
    else f = s | ((e + 112) << 23) | (m << 13);
    float out; memcpy(&out, &f, 4); return out;
}

static int64_t floordiv(int64_t a, int64_t b) { int64_t q = a / b; return (a % b != 0 && ((a < 0) != (b < 0))) ? q - 1 : q; }

static void seterr(char *err, size_t n, const char *msg) { if (err && n) snprintf(err, n, "%s", msg); }

/* ------------------------------------------------------------------ LZMA */
static void *lz_alloc(ISzAllocPtr p, size_t size) { (void)p; return malloc(size); }
static void lz_free(ISzAllocPtr p, void *a) { (void)p; free(a); }
static const ISzAlloc g_lz_alloc = { lz_alloc, lz_free };

/* props8: u8 lc, u8 lp, u8 pb, u8 0, u32 dict (section §4). Raw LZMA1, known output size. */
static int lz_unpack(const uint8_t *props8, const uint8_t *in, size_t inlen, uint8_t *out, size_t outlen) {
    unsigned lc = props8[0], lp = props8[1], pb = props8[2];
    uint32_t dict = rd32(props8 + 4);
    if (lc > 8 || lp > 4 || pb > 4 || dict < 4096 || dict > (1u << 20)) return -1;
    Byte p[5] = { (Byte)((pb * 5 + lp) * 9 + lc), (Byte)dict, (Byte)(dict >> 8), (Byte)(dict >> 16), (Byte)(dict >> 24) };
    CLzmaDec d;
    LzmaDec_Construct(&d);
    if (LzmaDec_Allocate(&d, p, 5, &g_lz_alloc) != SZ_OK) return -1;
    LzmaDec_Init(&d);
    SizeT ol = outlen, il = inlen;
    ELzmaStatus st;
    SRes r = LzmaDec_DecodeToBuf(&d, out, &ol, in, &il, LZMA_FINISH_ANY, &st);
    LzmaDec_Free(&d, &g_lz_alloc);
    return (r == SZ_OK && ol == outlen) ? 0 : -1;
}

/* ------------------------------------------------------------------ track */
struct azm_track {
    int64_t length;
    int32_t offset;
    int nb;                 /* bands */
    int nframes;            /* mask frames */
    uint8_t *mask;          /* nframes * 3 * nb, values 0..qmax (bass, vocals', drums') */
    float qinv;             /* 1 / qmax */
    float *bass;            /* nbs * 2 at 1050 Hz, or NULL */
    int64_t nbs;
    uint8_t *wave;          /* 4 * WAVE_BUCKETS or NULL */
    uint16_t bj[NBINS];     /* per bin: lower band index for frequency interpolation */
    float bt[NBINS];        /* per bin: weight of band bj+1 */
    float W[NBINS];         /* bass waveform weight */
    float h[UP_TAPS];       /* upsampling FIR */
    size_t bytes;
};

static double bessel_i0(double x) {
    double s = 1, t = 1;
    for (int k = 1; k < 60; k++) { t *= (x / (2 * k)) * (x / (2 * k)); s += t; if (t < 1e-17 * s) break; }
    return s;
}

/* scipy.signal.firwin(841, 1/42, window=("kaiser", 5.0)) * 42 */
static void make_up_fir(float *h) {
    double tmp[UP_TAPS], sum = 0, c = 1.0 / BASS_DEC, beta = 5.0, i0b = bessel_i0(beta);
    for (int n = 0; n < UP_TAPS; n++) {
        double m = n - (UP_TAPS - 1) / 2.0, x = c * m;
        double sinc = (x == 0) ? 1.0 : sin(M_PI * x) / (M_PI * x);
        double r = 2.0 * n / (UP_TAPS - 1) - 1.0;
        double w = bessel_i0(beta * sqrt(fmax(0.0, 1.0 - r * r))) / i0b;
        tmp[n] = c * sinc * w; sum += tmp[n];
    }
    for (int n = 0; n < UP_TAPS; n++) h[n] = (float)(tmp[n] / sum * BASS_DEC);
}

static int find_section(const uint8_t *d, size_t len, uint32_t nsec, const char *type, const uint8_t **out, size_t *outlen) {
    for (uint32_t i = 0; i < nsec; i++) {
        const uint8_t *s = d + 64 + 24 * i;
        if (memcmp(s, type, 4) != 0) continue;
        uint64_t off = rd64(s + 4), ln = rd64(s + 12);
        if (off < 64 || off > len || ln > len - off) return -2;
        if (crc32_buf(d + off, ln) != rd32(s + 20)) return -2;
        *out = d + off; *outlen = (size_t)ln;
        return 0;
    }
    return -1;
}

azm_track *azm_track_load(const uint8_t *d, size_t len, uint64_t expect_fp, char *err, size_t errlen) {
    crc_init();
    if (len < 64 || memcmp(d, "AZMASK\0\1", 8) != 0) { seterr(err, errlen, "not an AZM file"); return NULL; }
    if (crc32_buf(d, 44) != rd32(d + 44)) { seterr(err, errlen, "header CRC"); return NULL; }
    if (rd16(d + 8) != 1) { seterr(err, errlen, "unsupported major version"); return NULL; }
    uint32_t flags = rd32(d + 12), nsec = rd32(d + 40);
    int64_t length = (int64_t)rd64(d + 20);
    if (rd32(d + 16) != SR || length <= 0 || length > (int64_t)2 * 3600 * SR || nsec > 16 || 64 + 24 * (size_t)nsec > len) {
        seterr(err, errlen, "header values"); return NULL;
    }
    if (expect_fp && rd64(d + 32) != expect_fp) { seterr(err, errlen, "fingerprint mismatch"); return NULL; }

    azm_track *t = calloc(1, sizeof *t);
    if (!t) { seterr(err, errlen, "out of memory"); return NULL; }
    t->length = length;
    t->offset = (int32_t)rd32(d + 28);
    t->bytes = sizeof *t;
    const uint8_t *s; size_t sl;
    uint16_t edges[NBINS + 1];

    /* BAND */
    if (find_section(d, len, nsec, "BAND", &s, &sl) || sl < 4) { seterr(err, errlen, "BAND missing"); goto fail; }
    t->nb = (int)rd16(s);
    if (rd16(s + 2) != NFFT || t->nb < 1 || t->nb > NBINS || sl < 4 + 2 * (size_t)(t->nb + 1)) { seterr(err, errlen, "BAND bad"); goto fail; }
    for (int i = 0; i <= t->nb; i++) edges[i] = (uint16_t)rd16(s + 4 + 2 * i);
    if (edges[0] != 0 || edges[t->nb] != NBINS) { seterr(err, errlen, "BAND edges"); goto fail; }
    for (int i = 0; i < t->nb; i++) if (edges[i + 1] <= edges[i]) { seterr(err, errlen, "BAND order"); goto fail; }

    /* MASK */
    if (find_section(d, len, nsec, "MASK", &s, &sl) || sl < 24) { seterr(err, errlen, "MASK missing"); goto fail; }
    {
        uint32_t F = rd32(s), hop = rd16(s + 4), bits = s[6], M = s[7], nb = rd16(s + 8), bf = rd16(s + 10), nbk = rd32(s + 12);
        if (hop != MASK_HOP || M != 3 || nb != (uint32_t)t->nb || bf == 0 || F == 0 || bits < 1 || bits > 8 ||
            nbk != (F + bf - 1) / bf || 24 + 8 * (size_t)nbk > sl) { seterr(err, errlen, "MASK header"); goto fail; }
        t->nframes = (int)F;
        t->qinv = 1.0f / (float)((1u << bits) - 1);
        size_t fsz = 3 * (size_t)nb;
        t->mask = malloc((size_t)F * fsz);
        if (!t->mask) { seterr(err, errlen, "out of memory"); goto fail; }
        t->bytes += (size_t)F * fsz;
        const uint8_t *props = s + 16, *idx = s + 24, *data = s + 24 + 8 * (size_t)nbk;
        size_t datalen = sl - (24 + 8 * (size_t)nbk);
        for (uint32_t k = 0; k < nbk; k++) {
            uint32_t off = rd32(idx + 8 * k), cl = rd32(idx + 8 * k + 4);
            uint32_t n = (k + 1) * bf <= F ? bf : F - k * bf;
            uint8_t *dst = t->mask + (size_t)k * bf * fsz;
            if ((size_t)off + cl > datalen || lz_unpack(props, data + off, cl, dst, n * fsz)) { seterr(err, errlen, "MASK block"); goto fail; }
            /* un-delta: zigzag -> cumulative sum inside the block */
            for (size_t v = 0; v < fsz; v++) {
                int acc = 0;
                for (uint32_t f = 0; f < n; f++) {
                    uint8_t z = dst[f * fsz + v];
                    acc += (z >> 1) ^ -(int)(z & 1);
                    if (acc < 0 || acc > (int)((1u << bits) - 1)) { seterr(err, errlen, "MASK value"); goto fail; }
                    dst[f * fsz + v] = (uint8_t)acc;
                }
            }
        }
    }

    /* BASW (optional) */
    if ((flags & 1) && find_section(d, len, nsec, "BASW", &s, &sl) == 0 && sl >= 24) {
        uint32_t dec = rd16(s), ch = s[2], bits = s[3], bf = rd16(s + 4), sf = rd16(s + 6), nbk = rd32(s + 8), n = rd32(s + 12);
        if (dec != BASS_DEC || (ch != 1 && ch != 2) || bits != 8 || sf == 0 || bf % sf || 24 + 8 * (size_t)nbk > sl) { seterr(err, errlen, "BASW header"); goto fail; }
        uint32_t spb = bf * MASK_HOP / BASS_DEC, sps = sf * MASK_HOP / BASS_DEC;
        if (nbk != (n + spb - 1) / spb) { seterr(err, errlen, "BASW blocks"); goto fail; }
        t->nbs = n;
        t->bass = malloc((size_t)n * 2 * sizeof(float));
        uint8_t *raw = malloc((size_t)spb * ch + ((spb + sps - 1) / sps) * ch * 2);
        if (!t->bass || !raw) { free(raw); seterr(err, errlen, "out of memory"); goto fail; }
        t->bytes += (size_t)n * 2 * sizeof(float);
        const uint8_t *props = s + 16, *idx = s + 24, *data = s + 24 + 8 * (size_t)nbk;
        size_t datalen = sl - (24 + 8 * (size_t)nbk);
        for (uint32_t k = 0; k < nbk; k++) {
            uint32_t m = (k + 1) * spb <= n ? spb : n - k * spb, nsc = (m + sps - 1) / sps;
            uint32_t off = rd32(idx + 8 * k), cl = rd32(idx + 8 * k + 4);
            size_t rawlen = (size_t)nsc * ch * 2 + (size_t)m * ch;
            if ((size_t)off + cl > datalen || lz_unpack(props, data + off, cl, raw, rawlen)) { free(raw); seterr(err, errlen, "BASW block"); goto fail; }
            const uint8_t *z = raw + nsc * ch * 2;
            uint8_t acc[2] = { 0, 0 };
            for (uint32_t i = 0; i < m; i++)
                for (uint32_t c = 0; c < ch; c++) {
                    acc[c] = (uint8_t)(acc[c] + z[i * ch + c]);
                    float sc = half_to_float((uint16_t)rd16(raw + ((i / sps) * ch + c) * 2));
                    float v = (float)(int8_t)acc[c] / 127.0f * sc;
                    size_t o = ((size_t)k * spb + i) * 2;
                    t->bass[o + c] = v;
                    if (ch == 1) t->bass[o + 1] = v;
                }
        }
        free(raw);
    }

    /* WAVE (optional, display only) */
    if ((flags & 4) && find_section(d, len, nsec, "WAVE", &s, &sl) == 0 && sl > 16) {
        uint32_t nbk = rd32(s), ns = rd16(s + 4);
        if (nbk == WAVE_BUCKETS && ns == 4 && (t->wave = malloc(4 * WAVE_BUCKETS))) {
            if (lz_unpack(s + 8, s + 16, sl - 16, t->wave, 4 * WAVE_BUCKETS)) { free(t->wave); t->wave = NULL; }
            else t->bytes += 4 * WAVE_BUCKETS;
        }
    }

    /* per-bin tables (spec §6) */
    {
        double c[NBINS];
        for (int j = 0; j < t->nb; j++) c[j] = (edges[j] + edges[j + 1] - 1) / 2.0;
        int j = 0;
        for (int k = 0; k < NBINS; k++) {
            if (t->nb == 1) { t->bj[k] = 0; t->bt[k] = 0; continue; }
            while (j < t->nb - 2 && c[j + 1] < k) j++;   /* searchsorted(c, k) - 1, clipped */
            double tt = (k - c[j]) / (c[j + 1] - c[j]);
            t->bj[k] = (uint16_t)j;
            t->bt[k] = (float)(tt < 0 ? 0 : tt > 1 ? 1 : tt);
        }
        for (int k = 0; k < NBINS; k++) {
            double f = (double)k * SR / NFFT, x = (f - 120.0) / 60.0;
            x = x < 0 ? 0 : x > 1 ? 1 : x;
            t->W[k] = t->bass ? (float)(0.5 + 0.5 * cos(M_PI * x)) : 0.0f;
        }
        make_up_fir(t->h);
    }
    return t;
fail:
    azm_track_free(t);
    return NULL;
}

void azm_track_free(azm_track *t) {
    if (!t) return;
    free(t->mask); free(t->bass); free(t->wave); free(t);
}
int64_t azm_track_length(const azm_track *t) { return t ? t->length : 0; }
size_t azm_track_bytes(const azm_track *t) { return t ? t->bytes : 0; }
const uint8_t *azm_track_wave(const azm_track *t, int stem, uint32_t *buckets) {
    if (!t || !t->wave || stem < 0 || stem > 3) return NULL;
    if (buckets) *buckets = WAVE_BUCKETS;
    return t->wave + (size_t)stem * WAVE_BUCKETS;
}

/* ------------------------------------------------------------------ engine */
struct azm_engine {
    _Atomic(const azm_track *) track;
    _Atomic uint32_t gain_bits[AZM_NSTEMS];
    PFFFT_Setup *fft;
    float *win, *fin, *X[2], *B[2], *work, *A, *C;
    float *in;      /* widened original PCM, interleaved: up to CHUNK + 3*NFFT/2 frames (CHUNK + 2*NFFT allocated) */
    float *acc;     /* output accumulator, interleaved: CHUNK frames */
    float bandm[3][NBINS]; /* per-band masks of the current frame (time-interpolated) */
    /* processed-frame cache: output of frame j (windowed, normalized), both channels.
     * Valid only for the same track and the same gains, so it never changes the result. */
    float *cache;                 /* NCACHE * 2 * NFFT */
    int64_t cj[NCACHE];
    const azm_track *ct[NCACHE];
    float cg[NCACHE][AZM_NSTEMS];
    uint8_t cvalid[NCACHE];
    uint64_t hits, misses;        /* statistics, read by tests / logs */
    float prev_g[NOUT][AZM_NSTEMS]; /* gains used by the previous call, per output */
    uint8_t prev_valid[NOUT];
    float *orig_save, *xfbuf;     /* XF frames each, interleaved */
};

azm_engine *azm_engine_new(void) {
    azm_engine *e = calloc(1, sizeof *e);
    if (!e) return NULL;
    e->fft = pffft_new_setup(NFFT, PFFFT_REAL);
    size_t fl = NFFT * sizeof(float);
    e->win = pffft_aligned_malloc(fl); e->fin = pffft_aligned_malloc(fl); e->work = pffft_aligned_malloc(fl);
    for (int c = 0; c < 2; c++) { e->X[c] = pffft_aligned_malloc(fl); e->B[c] = pffft_aligned_malloc(fl); }
    e->A = pffft_aligned_malloc(NBINS * sizeof(float)); e->C = pffft_aligned_malloc(NBINS * sizeof(float));
    e->in = pffft_aligned_malloc((size_t)(CHUNK + 2 * NFFT) * 2 * sizeof(float));
    e->acc = pffft_aligned_malloc((size_t)CHUNK * 2 * sizeof(float));
    e->cache = pffft_aligned_malloc((size_t)NCACHE * 2 * NFFT * sizeof(float));
    e->orig_save = pffft_aligned_malloc((size_t)XF * 2 * sizeof(float));
    e->xfbuf = pffft_aligned_malloc((size_t)XF * 2 * sizeof(float));
    if (!e->cache || !e->orig_save || !e->xfbuf || !e->fft || !e->win || !e->fin || !e->work || !e->X[0] || !e->X[1] || !e->B[0] || !e->B[1] || !e->A || !e->C || !e->in || !e->acc) {
        azm_engine_free(e); return NULL;
    }
    for (int i = 0; i < NFFT; i++) e->win[i] = (float)(0.5 - 0.5 * cos(2 * M_PI * i / NFFT));
    float one[AZM_NSTEMS] = { 1, 1, 1, 1 };
    azm_engine_set_gains(e, one);
    atomic_store(&e->track, NULL);
    return e;
}

void azm_engine_free(azm_engine *e) {
    if (!e) return;
    if (e->fft) pffft_destroy_setup(e->fft);
    void *p[] = { e->win, e->fin, e->work, e->X[0], e->X[1], e->B[0], e->B[1], e->A, e->C, e->in, e->acc, e->cache, e->orig_save, e->xfbuf };
    for (size_t i = 0; i < sizeof p / sizeof *p; i++) if (p[i]) pffft_aligned_free(p[i]);
    free(e);
}

void azm_engine_set_track(azm_engine *e, const azm_track *t) { atomic_store_explicit(&e->track, t, memory_order_release); }

void azm_engine_set_gains(azm_engine *e, const float g[AZM_NSTEMS]) {
    for (int i = 0; i < AZM_NSTEMS; i++) {
        uint32_t b; memcpy(&b, &g[i], 4);
        atomic_store_explicit(&e->gain_bits[i], b, memory_order_relaxed);
    }
}

/* Masks of deck frame j (centered on deck sample 512*j), interpolated in time, per band. */
static void frame_band_masks(azm_engine *e, const azm_track *t, int64_t j) {
    double p = (double)(j * D_HOP - t->offset) / MASK_HOP;
    if (p < 0) p = 0;
    if (p > t->nframes - 1) p = t->nframes - 1;
    int i0 = (int)p, i1 = i0 + 1 < t->nframes ? i0 + 1 : i0;
    float w = (float)(p - i0), q = t->qinv;
    const uint8_t *a = t->mask + (size_t)i0 * 3 * t->nb, *b = t->mask + (size_t)i1 * 3 * t->nb;
    for (int m = 0; m < 3; m++)
        for (int k = 0; k < t->nb; k++)
            e->bandm[m][k] = ((float)a[m * t->nb + k] * (1 - w) + (float)b[m * t->nb + k] * w) * q;
}

/* Per-bin real gains A (on X) and C (on the bass waveform spectrum), spec §6 single-mask form.
 * Returns 1 when C is non-zero somewhere (bass waveform spectrum needed). */
static int frame_gains(azm_engine *e, const azm_track *t, const float g[4]) {
    int needB = 0;
    for (int k = 0; k < NBINS; k++) {
        int j = t->bj[k]; float w = t->bt[k];
        int j1 = (t->nb > 1) ? j + 1 : j;
        float mb = e->bandm[0][j] * (1 - w) + e->bandm[0][j1] * w;
        float mv = e->bandm[1][j] * (1 - w) + e->bandm[1][j1] * w;
        float md = e->bandm[2][j] * (1 - w) + e->bandm[2][j1] * w;
        mb = mb < 0 ? 0 : mb > 1 ? 1 : mb;
        mv = mv < 0 ? 0 : mv > 1 ? 1 : mv;
        md = md < 0 ? 0 : md > 1 ? 1 : md;
        float mh = 1 - mv - md; mh = mh < 0 ? 0 : mh;
        float mt = g[AZM_VOCALS] * mv + g[AZM_DRUMS] * md + g[AZM_HARMONIC] * mh;
        float W = t->W[k], omw = (1 - W) * mb;
        e->A[k] = g[AZM_BASS] * omw + (1 - omw) * mt;
        e->C[k] = W * (g[AZM_BASS] - mt);
        if (e->C[k] > 1e-9f || e->C[k] < -1e-9f) needB = 1;
    }
    return needB;
}

/* Upsampled bass waveform for deck samples [s, s+NFFT), windowed, into e->fin per channel. */
static void bass_frame(azm_engine *e, const azm_track *t, int64_t s, int c) {
    const int64_t nup = t->nbs * BASS_DEC;
    for (int i = 0; i < NFFT; i++) {
        int64_t u = s + i - t->offset;
        float v = 0;
        if (u >= 0 && u < nup) {
            int64_t jlo = floordiv(u - UP_DELAY + BASS_DEC - 1, BASS_DEC), jhi = floordiv(u + UP_DELAY, BASS_DEC);
            if (jlo < 0) jlo = 0;
            if (jhi > t->nbs - 1) jhi = t->nbs - 1;
            for (int64_t jj = jlo; jj <= jhi; jj++) v += t->bass[jj * 2 + c] * t->h[u + UP_DELAY - BASS_DEC * jj];
        }
        e->fin[i] = v * e->win[i];
    }
}

static int cache_hit(const azm_engine *e, int slot, int64_t j, const azm_track *t, const float g[4]) {
    return e->cvalid[slot] && e->cj[slot] == j && e->ct[slot] == t && !memcmp(e->cg[slot], g, sizeof e->cg[slot]);
}

/* Compute frame j into its cache slot. src: original PCM for deck samples [j*512-1024, +2048). */
static void compute_frame(azm_engine *e, const azm_track *t, const float g[4], int64_t j, const float *src, int slot) {
    const float norm = 1.0f / ((float)NFFT * OLA_NORM);
    int64_t s = j * D_HOP - HALF;
    for (int ch = 0; ch < 2; ch++) {
        for (int i = 0; i < NFFT; i++) e->fin[i] = src[i * 2 + ch] * e->win[i];
        pffft_transform_ordered(e->fft, e->fin, e->X[ch], e->work, PFFFT_FORWARD);
    }
    frame_band_masks(e, t, j);
    int needB = frame_gains(e, t, g) && t->bass;
    float *out = e->cache + (size_t)slot * 2 * NFFT;
    for (int ch = 0; ch < 2; ch++) {
        float *X = e->X[ch], *B = e->B[ch];
        if (needB) {
            bass_frame(e, t, s, ch);
            pffft_transform_ordered(e->fft, e->fin, B, e->work, PFFFT_FORWARD);
            X[0] = e->A[0] * X[0] + e->C[0] * B[0];
            X[1] = e->A[NBINS - 1] * X[1] + e->C[NBINS - 1] * B[1];
            for (int k = 1; k < NBINS - 1; k++) {
                X[2 * k] = e->A[k] * X[2 * k] + e->C[k] * B[2 * k];
                X[2 * k + 1] = e->A[k] * X[2 * k + 1] + e->C[k] * B[2 * k + 1];
            }
        } else {
            X[0] *= e->A[0];
            X[1] *= e->A[NBINS - 1];
            for (int k = 1; k < NBINS - 1; k++) { X[2 * k] *= e->A[k]; X[2 * k + 1] *= e->A[k]; }
        }
        pffft_transform_ordered(e->fft, X, e->fin, e->work, PFFFT_BACKWARD);
        for (int i = 0; i < NFFT; i++) out[ch * NFFT + i] = e->fin[i] * e->win[i] * norm;
    }
    e->cj[slot] = j; e->ct[slot] = t; memcpy(e->cg[slot], g, sizeof e->cg[slot]); e->cvalid[slot] = 1;
}

/* Render the stem mix with gains g for [pos, pos+n) into dst. 0 on a read error. */
static int render(azm_engine *e, const azm_track *t, const float g[4], int64_t pos, int64_t n, float *dst,
                  azm_read_fn rd, void *rdctx) {
    for (int64_t c0 = pos; c0 < pos + n; c0 += CHUNK) {
        int64_t m = pos + n - c0 < CHUNK ? pos + n - c0 : CHUNK;
        int64_t j0 = floordiv(c0 - HALF, D_HOP) + 1;
        int64_t j1 = -floordiv(-(c0 + m + HALF), D_HOP) - 1;
        /* frames missing from the cache: read only the original PCM they need */
        int64_t u0 = -1, u1 = -1;
        for (int64_t j = j0; j <= j1; j++)
            if (!cache_hit(e, (int)(j & (NCACHE - 1)), j, t, g)) { if (u0 < 0) u0 = j; u1 = j; }
        if (u0 >= 0) {
            int64_t in0 = u0 * D_HOP - HALF, inlen = (u1 - u0) * D_HOP + NFFT;
            if (rd(rdctx, in0, inlen, e->in)) return 0;
            for (int64_t j = u0; j <= u1; j++) {
                int slot = (int)(j & (NCACHE - 1));
                if (cache_hit(e, slot, j, t, g)) { e->hits++; continue; }
                compute_frame(e, t, g, j, e->in + (j * D_HOP - HALF - in0) * 2, slot);
                e->misses++;
            }
        }
        memset(e->acc, 0, (size_t)m * 2 * sizeof(float));
        for (int64_t j = j0; j <= j1; j++) {
            const float *fr = e->cache + (size_t)(j & (NCACHE - 1)) * 2 * NFFT;
            int64_t s = j * D_HOP - HALF;
            int64_t a = s < c0 ? c0 - s : 0, b = s + NFFT > c0 + m ? c0 + m - s : NFFT;
            for (int ch = 0; ch < 2; ch++)
                for (int64_t i = a; i < b; i++) e->acc[(s + i - c0) * 2 + ch] += fr[ch * NFFT + i];
        }
        memcpy(dst + (c0 - pos) * 2, e->acc, (size_t)m * 2 * sizeof(float));
    }
    return 1;
}

static int unity(const float g[4]) { return g[0] == 1.0f && g[1] == 1.0f && g[2] == 1.0f && g[3] == 1.0f; }

/* dst holds the original on entry. Gains equal to the previous call's: plain render (or
 * passthrough at unity). Different gains: the first XF frames crossfade from the old result
 * to the new one, whatever the two states are (original <-> masks, mask <-> mask). */
static int process_gains(azm_engine *e, int id, const azm_track *t, const float g[4], int64_t pos, int64_t n,
                         float *dst, azm_read_fn rd, void *rdctx) {
    int changed = e->prev_valid[id] && memcmp(e->prev_g[id], g, sizeof e->prev_g[id]) != 0;
    int64_t xf = changed ? (n < XF ? n : XF) : 0;
    if (xf) memcpy(e->orig_save, dst, (size_t)xf * 2 * sizeof(float));
    int wrote = unity(g) ? 0 : render(e, t, g, pos, n, dst, rd, rdctx);
    if (xf) {
        const float *old = e->orig_save;
        if (!unity(e->prev_g[id])) {
            memcpy(e->xfbuf, e->orig_save, (size_t)xf * 2 * sizeof(float));
            if (render(e, t, e->prev_g[id], pos, xf, e->xfbuf, rd, rdctx)) old = e->xfbuf;
        }
        for (int64_t i = 0; i < xf; i++) {
            float a = ((float)i + 0.5f) / (float)xf;
            for (int ch = 0; ch < 2; ch++) dst[i * 2 + ch] = old[i * 2 + ch] * (1 - a) + dst[i * 2 + ch] * a;
        }
        wrote = 1;
    }
    memcpy(e->prev_g[id], g, sizeof e->prev_g[id]);
    e->prev_valid[id] = 1;
    return wrote;
}

static void load_gains(azm_engine *e, float g[4]) {
    for (int i = 0; i < AZM_NSTEMS; i++) {
        uint32_t b = atomic_load_explicit(&e->gain_bits[i], memory_order_relaxed);
        memcpy(&g[i], &b, 4);
    }
}

int azm_engine_process(azm_engine *e, int64_t pos, int64_t n, float *dst, azm_read_fn rd, void *rdctx) {
    const azm_track *t = atomic_load_explicit(&e->track, memory_order_acquire);
    if (!t || n <= 0 || !dst || !rd) return 0;
    float g[AZM_NSTEMS];
    load_gains(e, g);
    return process_gains(e, 0, t, g, pos, n, dst, rd, rdctx);
}

int azm_engine_process_split(azm_engine *e, int64_t pos, int64_t n, float *dst_rest, float *dst_stem, int stem,
                             azm_read_fn rd, void *rdctx) {
    const azm_track *t = atomic_load_explicit(&e->track, memory_order_acquire);
    if (!t || n <= 0 || !dst_rest || !dst_stem || !rd || stem < 0 || stem >= AZM_NSTEMS) return 0;
    float g[AZM_NSTEMS], gs[AZM_NSTEMS] = { 0, 0, 0, 0 }, gr[AZM_NSTEMS];
    load_gains(e, g);
    memcpy(gr, g, sizeof gr);
    gs[stem] = g[stem]; gr[stem] = 0;
    memcpy(dst_stem, dst_rest, (size_t)n * 2 * sizeof(float));
    int a = process_gains(e, 1, t, gs, pos, n, dst_stem, rd, rdctx);
    int b = process_gains(e, 2, t, gr, pos, n, dst_rest, rd, rdctx);
    return a && b;
}
