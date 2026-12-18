# AZM v1 — mask stems for the XDJ-AZ

Status: **v1.0, stable.** Reader: [`src/azstem/azm/`](../src/azstem/azm) and
[`src/azstem/azm_stems.c`](../src/azstem/azm_stems.c) (the deck). Writer:
[`stems-app/crates/azm/`](../stems-app/crates/azm) (the AZ Stem app).

"Must" is what a reader (the deck) or a writer (an app) has to do; "should" is what the
reference implementation does.

## 1. Idea

The original track stays on the stick, untouched. For each track a `stems.azm` file (about
270–410 KB per minute) describes how to split the deck's own PCM into 4 stems — Vocals,
Harmonic (melody), Bass, Drums — with time-frequency masks, plus the bass waveform below
~150 Hz. The masks add up to 1: with every stem on, the output is the original, bit for bit.

## 2. Location, names, identity

The same rules as AZ-MODS stems ([STEMS-FORMAT.md](STEMS-FORMAT.md)):

```
<stick>/STEMS/<folder>/stems.azm
<stick>/STEMS/<folder>/source.json      {"file", "size", "mtime", "fp"} as AZ-MODS
```

- `<folder>`: `<key>`, `<key>_`, `<key>-XXXXXXXX` (key = the track's file name without its last
  extension; compared byte for byte, ignoring ASCII case only; `_` when the name ends in `.` or a
  space or is a reserved Windows name; `XXXXXXXX` = CRC-32 of the path relative to the stick,
  when `<key>` already holds another song).
- Identity: `source.json` as AZ-MODS (file + size, then the FNV-1a 64 fingerprint). The AZM
  header repeats the fingerprint: a reader **must** reject a `stems.azm` whose fingerprint does
  not match the loaded file, when `source.json` is missing or does not decide.
- A folder may also hold AZ-MODS `.ogg` stems: the AZM reader **must** ignore them, and the
  AZ-MODS reader ignores `stems.azm`.
- Atomic writes: a staging folder `STEMS/.azm-<random>/` and one rename; inside an existing
  folder, `stems.azm.tmp` and a rename per file. Readers ignore names that start with `.`. The
  writer removes the AppleDouble `._*` files macOS creates on FAT/exFAT.

## 3. Deck timeline and offset

- Everything refers to the **deck's PCM**: 44 100 Hz, stereo, decoded from the very start of the
  file **keeping** the MP3 encoder delay (and AAC priming). The deck resamples 48 kHz files to
  44.1 kHz before its cache: the timeline is 44.1 kHz either way.
- `length` (header): samples of that decode.
- `offset` (header, i32): mask frame 0 and bass sample 0 sit on deck sample `offset`. The
  reference writer decodes like the deck and writes `offset = 0`.
- The deck's resampler for non-44.1 kHz sources adds a fixed delay per source rate (e.g. 27
  samples at 48 kHz). The reader compensates it (AZ-MODS' table in `ofsload.c`); a writer does
  not need to.

## 4. Container (little-endian)

### Header — 64 bytes

| Offset | Type | Field |
|---|---|---|
| 0 | 8 bytes | magic `41 5A 4D 41 53 4B 00 01` ("AZMASK\0\1") |
| 8 | u16 | major version = 1 (a reader **must** reject other majors) |
| 10 | u16 | minor version = 0 (compatible additions; a reader ignores what it does not know) |
| 12 | u32 | flags: bit0 BASW present, bit1 BASW stereo, bit2 WAVE present |
| 16 | u32 | sample rate = 44100 |
| 20 | i64 | `length` (1 … 2 h × 44100) |
| 28 | i32 | `offset` |
| 32 | u64 | FNV-1a 64 fingerprint of the audio file (AZ-MODS' algorithm) |
| 40 | u32 | number of sections (≤ 16) |
| 44 | u32 | CRC-32 (IEEE, as zlib) of bytes 0..43 |
| 48 | 16 bytes | reserved, 0 |

### Section table — 24 bytes per section, right after the header

| Type | Field |
|---|---|
| 4 ASCII bytes | type: `BAND`, `MASK`, `BASW`, `WAVE`, `META` |
| u64 | offset from the start of the file |
| u64 | length |
| u32 | CRC-32 of the section data |

Sections are 8-byte aligned. A section with a bad CRC or outside the file is "absent".
`BAND` and `MASK` are required: without either, the deck plays the original.

### Compression

**Raw LZMA1** blocks (no .lzma header) with `lc=3, lp=0, pb=2`, 64 KiB dictionary; each
compressed section carries its properties in 8 bytes: `u8 lc, u8 lp, u8 pb, u8 0, u32 dict`.
Each block decodes on its own with a known decompressed size (LZMA SDK `LzmaDec`, public domain,
no dynamic allocation). The stream may end with the end marker.

## 5. Sections

### BAND
`u16 n_bands, u16 nfft (=2048)`, then `n_bands+1` × u16 edges, in bins of a 2048-point FFT at
44.1 kHz (bin = 21.533 Hz). Band j = bins `[e[j], e[j+1])`. First edge 0, last 1025, increasing.
v1 uses 150 nominal mel bands (some merged at low frequency so each is at least 1 bin wide).

### MASK
16-byte header: `u32 n_frames, u16 hop (=882), u8 bits (=4), u8 n_masks (=3), u16 n_bands,
u16 block_frames (=256), u32 n_blocks`; 8 bytes of LZMA properties; an index of `n_blocks` ×
(`u32` offset from the start of the data, `u32` compressed length); data.

Block k = frames `[256k, 256k+256)`. Decompressed: for each frame, for each mask (order
**bass, vocals', drums'**), for each band, one byte = zigzag of the difference from the same
value in the previous frame **of the same block** (0 for the first frame).
zigzag(d) = `(d << 1) ^ (d >> 15)`; value = running sum, integer 0..15; mask = value/15.
Constraint: `vocals' + drums' ≤ 15`. **Frame k is centred on deck sample `offset + 882·k`** (50/s).

### BASW (bass waveform)
16-byte header: `u16 decimation (=42), u8 channels (1|2), u8 bits (=8), u16 block_frames (=256),
u16 scale_frames (=64), u32 n_blocks, u32 n_samples`; LZMA properties; index; data.

Rate 1050 Hz; sample j sits on deck sample `offset + 42·j`. Block k = 5376 samples per channel
(= 256 mask frames). Decompressed: `ceil(m/1344)` × `channels` float16 scales (one every 1344
samples = 64 frames), then `m` × `channels` interleaved bytes: difference modulo 256 from the
previous sample of the block (0 for the first); int8 sample = running sum mod 256;
value = int8/127 × scale.

Reconstruction at 44.1 kHz (normative): insert 41 zeros between samples (factor 42), filter with
the FIR `h = firwin(841, 1/42, window=("kaiser", 5.0)) × 42` (scipy), remove the 420-sample
delay. Mono: the same signal on both channels.

### WAVE (waveforms for the screen)
`u32 buckets (=65536), u16 n_stems (=4), u16 0`, LZMA properties, one LZMA block of 4 × buckets
bytes: per stem (vocals, harmonic, bass, drums), the left-channel peak of each bucket of the deck
timeline `[0, length)`, scaled so that the largest peak across all stems is 255. The same content
as AZ-MODS' `azstem.env`, ready-made (no decoding on the deck).

### META
UTF-8 text, one `key=value` line per entry: `engine`, `encoder`, `created`, `source_name`,
`stems_len`, `offset_samples`. Informational only.

## 6. Reconstruction (normative)

STFT of the deck's PCM: periodic Hann 2048, hop 512, frame j centred on sample 512·j (reflect
padding at the edges of the track; in real time the deck uses the real context).
For frame j:

1. mask position `p = (512·j − offset) / 882`, clamped to `[0, n_frames−1]`; linear
   interpolation between frames `⌊p⌋` and `⌊p⌋+1`;
2. in frequency: the value at bin k is the linear interpolation between band centres
   `c_j = (e[j] + e[j+1] − 1)/2` (constant before the first and after the last centre);
3. `Mb`, `Mv'`, `Md'` clamped to [0,1]; `Mh' = max(0, 1 − Mv' − Md')`;
4. `W(k)` = 1 below 120 Hz, raised cosine down to 0 at 180 Hz, 0 above; `B` = STFT (same window
   and hop) of the reconstructed bass waveform (0 when BASW is absent, then W = 0);
5. stems in the STFT domain:
   ```
   bass     = W·B + (1−W)·Mb·X
   R        = X − bass
   vocals   = R·Mv'      drums = R·Md'      melody = R·Mh'
   output   = Σ g_i · stem_i  →  ISTFT (weighted overlap-add, normalised by Σ window²)
   ```
   With every `g_i = 1` the output is X: the deck **must** pass the original PCM through
   unchanged (no STFT) in that case.

Single-mask form (one FFT and one IFFT per channel): with `Mtot = gv·Mv' + gd·Md' + gh·Mh'`,
`output = [gb·(1−W)·Mb + (1 − (1−W)·Mb)·Mtot]·X + W·(gb − Mtot)·B`.

## 7. Reader rules (deck)

- Missing file, bad magic or header CRC, major ≠ 1, missing or inconsistent `BAND`/`MASK`,
  different fingerprint: **play the original**, never silence.
- An error in a block during playback: that stretch plays the original.
- A gain change: a linear ramp of at least 10 ms (no clicks).
- Outside `[offset, offset + 882·(n_frames−1)]` the masks are those of the first/last frame.

## 8. Writer (reference)

1. Decode "like the deck" (§3) and separate into 4 stems on that timeline.
2. Per-band energy of each stem: STFT 2048, hop 441, both channels summed; mask frame k =
   analysis frames 2k−1, 2k, 2k+1 weighted ½, 1, ½. `Mb = Eb/Etot`, `Mv' = Ev/(Ev+Eh+Ed)`,
   `Md' = Ed/(Ev+Eh+Ed)`; 4-bit quantisation with rounding, scaled down proportionally when
   `v'+d' > 15`.
3. Bass: 8th-order Butterworth low-pass at 250 Hz, zero phase, decimated by 42
   (`resample_poly`), 8 bits with a float16 scale every 1344 samples per channel.
4. WAVE and META, fingerprint, atomic write (§2).

## 9. Reference sizes

| Track | Length | File |
|---|---|---|
| test track A | 4:19 | 1421 KB |
| test track B | 2:45 | 1130 KB |
| test track C | 1:33 | 636 KB |
| test track D (48 kHz) | 5:20 | 1440 KB |

Deck RAM: the masks are decoded at load, about 1.3 MB per minute of track, plus the bass
waveform; no stem audio is held in memory. Measured on the emulator: 5–10 MB per deck.
