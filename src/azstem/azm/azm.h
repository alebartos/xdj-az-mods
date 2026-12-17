/* SPDX-License-Identifier: GPL-3.0-only
 * AZM v1 deck engine: mask-based stems applied to the deck's own PCM.
 * Spec: docs/FORMAT-AZM-v1.md. Reference: app/azm/decoder.py (render).
 *
 * Threads:
 *   azm_track_load / azm_track_free / azm_engine_new / azm_engine_free: any non-real-time thread.
 *   azm_engine_set_track / azm_engine_set_gains: any thread (atomics only).
 *   azm_engine_process: the audio thread. No allocation, no locks, no I/O, no syscalls.
 *
 * Read strategy (option 1, "lettura allargata"): for an output range [pos, pos+n) the engine
 * asks the caller for the ORIGINAL PCM over a wider range (one STFT window of context on each
 * side, frames anchored at absolute multiples of 512), so the output for a given position does
 * not depend on how EP147 splits its reads.
 */
#ifndef AZM_H
#define AZM_H
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum { AZM_VOCALS = 0, AZM_HARMONIC = 1, AZM_BASS = 2, AZM_DRUMS = 3, AZM_NSTEMS = 4 };

typedef struct azm_track azm_track;
typedef struct azm_engine azm_engine;

/* Parse and fully decode a stems.azm image (copied). expect_fp: the loaded audio file's
 * FNV-1a 64 fingerprint, or 0 to skip the check. Returns NULL on any error (err filled):
 * the caller then plays the original. */
azm_track *azm_track_load(const uint8_t *data, size_t len, uint64_t expect_fp, char *err, size_t errlen);
void azm_track_free(azm_track *t);
int64_t azm_track_length(const azm_track *t);
size_t azm_track_bytes(const azm_track *t);          /* memory held, for budgeting */
/* Display peaks: stem 0..3, returns 65536 u8 (or NULL when the file has no WAVE section). */
const uint8_t *azm_track_wave(const azm_track *t, int stem, uint32_t *buckets);

/* Read callback: fill dst (interleaved stereo float, n frames) with the ORIGINAL deck PCM
 * for deck samples [pos, pos+n). Positions outside the track must be zero-filled by the
 * callback. Return 0 on success; non-zero makes the engine leave the output untouched. */
typedef int (*azm_read_fn)(void *ctx, int64_t pos, int64_t n, float *dst);

/* max_read: largest n the caller will pass to azm_engine_process (bigger requests are
 * processed in chunks internally anyway; this only sizes nothing else). */
azm_engine *azm_engine_new(void);
void azm_engine_free(azm_engine *e);
/* Swap the track (NULL detaches). The previous track must not be freed until the audio
 * thread has left azm_engine_process at least once after this call. */
void azm_engine_set_track(azm_engine *e, const azm_track *t);
/* Target gains (0 = stem off, 1 = unity). All four exactly 1 -> passthrough. */
void azm_engine_set_gains(azm_engine *e, const float g[AZM_NSTEMS]);

/* Audio thread. dst holds the original PCM for [pos, pos+n) on entry (as EP147's
 * PageBuffer::read leaves it) and the stem mix on return. Returns 1 when dst was changed,
 * 0 when it was left as the original (passthrough, no track, or a read error). */
int azm_engine_process(azm_engine *e, int64_t pos, int64_t n, float *dst, azm_read_fn rd, void *rdctx);

/* Audio thread, for an effect on one stem: on entry dst_rest holds the original PCM; on
 * return dst_stem = that stem alone (with its gain) and dst_rest = the mix of the others.
 * Their sum equals azm_engine_process's output. Returns 1 when both were rendered. */
int azm_engine_process_split(azm_engine *e, int64_t pos, int64_t n, float *dst_rest, float *dst_stem, int stem,
                             azm_read_fn rd, void *rdctx);

#ifdef __cplusplus
}
#endif
#endif
