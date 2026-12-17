/* SPDX-License-Identifier: GPL-3.0-only
 * AZM stems: mask-based stems (STEMS/<folder>/stems.azm, docs/FORMAT-AZM-v1.md in the
 * xdj-az-stems project) played from EP147's own PCM. Included by azstem.c after
 * stem_envelopes.c and before key_shift.c.
 *
 * Load (loader thread, off-RT): stems.azm is read and fully decoded (masks ~1.3 MB/min of
 * track in RAM, no stems in RAM). Playback (audio thread): pbread_hook hands the source read
 * to azm_engine_process, which re-reads EP147's own PCM around the requested range through
 * the original PageBuffer::read and applies the combined mask. Any failure leaves EP147's
 * PCM untouched: the original plays, never silence.
 */
#include "azm/azm.h"

#define AZM_FILE "stems.azm"
#define AZM_MAX_BYTES (64L << 20)
#define AZM_POS_SAMPLE_OFF 0x18 /* Position field: source sample index (as key_shift.c) */

/* Engines per deck: EP147 can read one deck from two threads at once (seen in loops, two
 * streams ~0.1 s apart); an engine's buffers are not shareable, so each call takes a free one. */
#define AZM_NENG 2
static azm_engine *g_azm_eng[NDECK][AZM_NENG];
static _Atomic int g_azm_lock[NDECK][AZM_NENG];
static _Atomic long g_azm_conc[NDECK], g_azm_skip[NDECK]; /* engine 0 busy / all busy (original kept) */
static _Atomic(azm_track *) g_azm_trk[NDECK];
static _Atomic int g_azm_busy[NDECK]; /* audio threads inside azm_engine_process */
static _Atomic long g_azm_reads[NDECK];
/* Timing for probestat: the largest read handed to the engine, the slowest call (us), calls over
 * 2 ms and reads over 4096 frames, and the thread of the last slow call (to tell EP147's real-time
 * reader from a pre-render thread). */
static _Atomic long g_azm_maxn[NDECK], g_azm_maxus[NDECK], g_azm_slow[NDECK], g_azm_big[NDECK];
static _Atomic long g_azm_slowtid[NDECK], g_azm_lasttid[NDECK];
static long azm_us(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (long) t.tv_sec * 1000000L + t.tv_nsec / 1000;
}
static void azm_atomic_max(_Atomic long *a, long v) {
    long o = atomic_load_explicit(a, memory_order_relaxed);
    while (v > o && !atomic_compare_exchange_weak_explicit(a, &o, v, memory_order_relaxed, memory_order_relaxed)) {
    }
}
/* EP147's resampler delay for the loaded source (ofsload.c's table): a deck sample index holds
 * source time index - delay, so the engine runs at index - delay and reads at time + delay. */
static _Atomic long g_azm_delay[NDECK];
static long azm_src_delay(const char *src, int *rate_out); /* ofsload.c */

static inline int azm_active(int deck) {
    return deck >= 0 && deck < NDECK && atomic_load_explicit(&g_azm_trk[deck], memory_order_acquire) != NULL;
}

/* Detach and free a deck's AZM track. Off-RT only. Waits (bounded) for audio threads that
 * are still inside the engine; if one never leaves, the track is leaked rather than freed
 * under it. */
static void azm_drop(int d) {
    azm_track *t = atomic_exchange_explicit(&g_azm_trk[d], NULL, memory_order_acq_rel);
    if (!t)
        return;
    for (int k = 0; k < AZM_NENG; k++)
        if (g_azm_eng[d][k])
            azm_engine_set_track(g_azm_eng[d][k], NULL);
    for (int i = 0; i < 2000 && atomic_load_explicit(&g_azm_busy[d], memory_order_acquire); i++)
        usleep(1000);
    if (atomic_load_explicit(&g_azm_busy[d], memory_order_acquire)) {
        logln("azm: d%d engine still busy after 2 s: track leaked, not freed", d);
        return;
    }
    size_t held = azm_track_bytes(t);
    azm_track_free(t);
    logln("azm: d%d track freed (%zu KB)", d, held >> 10);
}

/* <folder>/stems.azm, name compared ignoring ASCII case, dot names skipped. */
static int azm_find(const char *folder, char *out, size_t n) {
    DIR *dir = opendir(folder);
    if (!dir)
        return 0;
    struct dirent *de;
    int ok = 0;
    while ((de = readdir(dir))) {
        if (de->d_name[0] == '.' || strcasecmp(de->d_name, AZM_FILE) != 0)
            continue;
        snprintf(out, n, "%s/%s", folder, de->d_name);
        ok = 1;
        break;
    }
    closedir(dir);
    return ok;
}

/* Called by load_stems_ogg once the track's folder is matched. Returns 1 when the folder's
 * stems.azm was loaded (the .ogg path is then skipped), 0 to fall back to AZ-MODS stems. */
static int azm_load_folder(int deck, const char *folder, const char *src) {
    char path[1200];
    if (deck < 0 || deck >= NDECK || !azm_find(folder, path, sizeof path))
        return 0;
    long t0 = ms_now();
    FILE *f = fopen(path, "rbe");
    if (!f)
        return 0;
    fseeko(f, 0, SEEK_END);
    long long len = ftello(f);
    fseeko(f, 0, SEEK_SET);
    if (len <= 0 || len > AZM_MAX_BYTES) {
        fclose(f);
        logln("azm: '%s' size %lld out of range", path, len);
        return 0;
    }
    uint8_t *buf = malloc((size_t) len);
    size_t got = buf ? fread(buf, 1, (size_t) len, f) : 0;
    fclose(f);
    if (got != (size_t) len) {
        free(buf);
        logln("azm: '%s' read failed", path);
        return 0;
    }
    /* identity: the header carries the audio file's FNV-1a 64 (source.json's algorithm) */
    unsigned long long fp = 0;
    if (src && src[0]) {
        struct stat st;
        srcid_t s = {src, 0, 0, 0};
        if (stat(src, &st) == 0) {
            s.size = (long long) st.st_size;
            if (file_fingerprint(&s))
                fp = s.fp;
        }
    }
    char err[96] = "";
    azm_track *t = azm_track_load(buf, (size_t) len, fp, err, sizeof err);
    free(buf);
    if (!t) {
        logln("azm: '%s' rejected (%s): AZ-MODS stems or the original play", path, err);
        return 0;
    }
    for (int k = 0; k < AZM_NENG; k++)
        if (!g_azm_eng[deck][k] && !(g_azm_eng[deck][k] = azm_engine_new())) {
            azm_track_free(t);
            logln("azm: d%d engine allocation failed", deck);
            return 0;
        }
    free_stems(deck); /* drops any previous AZ-MODS stems and AZM track (azm_drop) */
    /* the stem lanes azmod draws: precomputed in the file, no decode needed */
    uint32_t nb = 0;
    int have_env = 1;
    for (int k = 0; k < NSTEM; k++) {
        const uint8_t *w = azm_track_wave(t, k, &nb);
        if (!w || nb != AZW_N) {
            have_env = 0;
            break;
        }
    }
    if (have_env) {
        pthread_mutex_lock(&g_envp_lock);
        for (int k = 0; k < NSTEM; k++)
            memcpy(g_env[deck][k], azm_track_wave(t, k, NULL), AZW_N);
        g_env_total[deck] = (long) azm_track_length(t);
        g_env_filled[deck] = AZW_N;
        g_env_seeded[deck] = 1;
        g_env_hit[deck] = 1;
        pthread_mutex_unlock(&g_envp_lock);
        atomic_store_explicit(&g_env_ready[deck], 1, memory_order_release);
    }
    int srate = 0;
    long delay = azm_src_delay(src, &srate);
    atomic_store_explicit(&g_azm_delay[deck], delay, memory_order_relaxed);
    for (int k = 0; k < AZM_NENG; k++)
        azm_engine_set_track(g_azm_eng[deck][k], t);
    atomic_store_explicit(&g_azm_trk[deck], t, memory_order_release);
    deck_stems *dk = &g_dk[deck];
    atomic_store_explicit(&dk->stem_off, 0, memory_order_relaxed); /* offset is in the file */
    dk->stem_frames = (long) azm_track_length(t);                 /* opens the RT gate */
    atomic_store_explicit(&g_stem_present[deck], 0xFu, memory_order_relaxed);
    atomic_store_explicit(&g_stem_pending[deck], 0, memory_order_release);
    publish_deck_file(deck, "avail", "1");
    logln("azm: d%d loaded '%s' (%lld KB file, %zu KB RAM, fp %s, src %d Hz, delay %ld) in %ld ms", deck,
          path, len >> 10, azm_track_bytes(t) >> 10, fp ? "checked" : "unchecked", srate, delay,
          ms_now() - t0);
    return 1;
}

/* ------------------------------------------------------------------ audio thread */
typedef struct {
    void *self;
    const Pos32 *pos;
    long delay; /* engine time p is deck index p + delay */
} azm_rdctx;

/* The engine's widened read: EP147's original PCM for [p, p+n) from the same PageBuffer,
 * through the original (unhooked) read. Positions before the track start are zeros. */
static int azm_read_orig(void *ctx, int64_t p, int64_t n, float *dst) {
    azm_rdctx *c = ctx;
    int64_t z = p + c->delay < 0 ? (-(p + c->delay) < n ? -(p + c->delay) : n) : 0;
    if (z)
        memset(dst, 0, (size_t) z * 2 * sizeof(float));
    if (z == n)
        return 0;
    Pos32 q = *c->pos;
    long long s = (long long) (p + z + c->delay);
    memcpy(q.b + AZM_POS_SAMPLE_OFF, &s, 8);
    (void) g_orig_pbread(c->self, (Float2 *) (dst + z * 2), &q, (long long) (n - z));
    return 0;
}

/* pbread_hook's AZM branch. sc: the deck's control word (0x80 engaged, bits 0-3 vocals,
 * inst, bass, drums: the same order as AZM_VOCALS..AZM_DRUMS). */
static void azm_inject(int deck, void *self, Float2 *dst, const Pos32 *pos, long long start, long long n,
                       unsigned sc) {
    if (!g_azm_eng[deck][0] || n <= 0)
        return;
    int ek = 0;
    while (ek < AZM_NENG && atomic_exchange_explicit(&g_azm_lock[deck][ek], 1, memory_order_acquire))
        ek++;
    if (ek)
        atomic_fetch_add_explicit(&g_azm_conc[deck], 1, memory_order_relaxed);
    if (ek == AZM_NENG) {
        atomic_fetch_add_explicit(&g_azm_skip[deck], 1, memory_order_relaxed);
        return; /* every engine in use by another reader: this block plays the original */
    }
    azm_engine *e = g_azm_eng[deck][ek];
    atomic_fetch_add_explicit(&g_azm_busy[deck], 1, memory_order_acq_rel);
    if (atomic_load_explicit(&g_azm_trk[deck], memory_order_acquire)) {
        float sg[NSTEM], g[NSTEM];
        stem_gains(deck, sg);
        for (int k = 0; k < NSTEM; k++)
            g[k] = (sc & 0x80u) ? (((sc >> k) & 1u) ? sg[k] : 0.0f) : 1.0f;
        azm_engine_set_gains(e, g);
        long dl = atomic_load_explicit(&g_azm_delay[deck], memory_order_relaxed);
        azm_rdctx c = {self, pos, dl};
        long t0 = azm_us();
        azm_engine_process(e, start - dl, n, (float *) dst, azm_read_orig, &c);
        long dt = azm_us() - t0;
        atomic_fetch_add_explicit(&g_azm_reads[deck], 1, memory_order_relaxed);
        azm_atomic_max(&g_azm_maxn[deck], (long) n);
        azm_atomic_max(&g_azm_maxus[deck], dt);
        if (n > 4096)
            atomic_fetch_add_explicit(&g_azm_big[deck], 1, memory_order_relaxed);
        if (dt > 2000) {
            atomic_fetch_add_explicit(&g_azm_slow[deck], 1, memory_order_relaxed);
            atomic_store_explicit(&g_azm_slowtid[deck], (long) syscall(SYS_gettid), memory_order_relaxed);
        } else if ((atomic_load_explicit(&g_azm_reads[deck], memory_order_relaxed) & 1023) == 0)
            atomic_store_explicit(&g_azm_lasttid[deck], (long) syscall(SYS_gettid), memory_order_relaxed);
    }
    atomic_fetch_sub_explicit(&g_azm_busy[deck], 1, memory_order_acq_rel);
    atomic_store_explicit(&g_azm_lock[deck][ek], 0, memory_order_release);
}
