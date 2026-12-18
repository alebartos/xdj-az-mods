"""Icona di AZ Stem: quadrato arrotondato scuro con 4 barre (voce, melodia, basso, batteria).
Scrive icon-1024.png senza Pillow (numpy + zlib). Uso: python app-rs/resources/make_icon.py"""
import os, struct, zlib
import numpy as np
N = 1024
y, x = np.mgrid[0:N, 0:N] + 0.5
img = np.zeros((N, N, 4), np.float64)
# quadrato arrotondato (margine come le icone macOS), con antialias
m, r = 100, 185
dx = np.maximum(np.maximum(m + r - x, x - (N - m - r)), 0); dy = np.maximum(np.maximum(m + r - y, y - (N - m - r)), 0)
a = np.clip(r - np.hypot(dx, dy) + 0.5, 0, 1)
top, bot = np.array([0x26, 0x2a, 0x33]), np.array([0x12, 0x14, 0x19])
t = ((y - m) / (N - 2 * m)).clip(0, 1)[..., None]
img[..., :3] = top * (1 - t) + bot * t; img[..., 3] = a * 255
# 4 barre arrotondate, colori degli stem
cols = [(0x5b, 0x8f, 0xf0), (0x57, 0xc2, 0x7c), (0xe0, 0xa8, 0x4a), (0xf0, 0x70, 0x70)]
heights = [0.62, 0.44, 0.74, 0.52]
bw, gap = 118, 46; x0 = (N - (4 * bw + 3 * gap)) / 2; base = N - m - 150
for i, (c, h) in enumerate(zip(cols, heights)):
    l = x0 + i * (bw + gap); rr = bw / 2; tp = base - h * (N - 2 * m - 250)
    cx = np.clip(x, l + rr, l + bw - rr); cy = np.clip(y, tp + rr, base - rr)
    aa = np.clip(rr - np.hypot(x - cx, y - cy) + 0.5, 0, 1) * a
    img[..., :3] = img[..., :3] * (1 - aa[..., None]) + np.array(c) * aa[..., None]
px = img.round().clip(0, 255).astype(np.uint8)
raw = b"".join(b"\0" + px[i].tobytes() for i in range(N))
chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", N, N, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")
open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "icon-1024.png"), "wb").write(png)
