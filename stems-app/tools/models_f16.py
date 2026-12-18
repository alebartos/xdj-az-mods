"""Converts stemd's models to float16 (the same cast stemd applies at load time with
Precision::F16: every tensor to f16). Half the size, identical stems (verified).

    pip install mlx
    python3 tools/models_f16.py <folder with htdemucs.safetensors [stemd_roformer.safetensors]> [out]

out defaults to stems-app/models. The source weights come from stemd (Stemd.app downloads them
on first run, or get them from the models-v2/models-v3 releases of github.com/nsaintot/stemd)."""
import os, sys
import mlx.core as mx
SRC = sys.argv[1]
DST = sys.argv[2] if len(sys.argv) > 2 else os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "models")
os.makedirs(DST, exist_ok=True)
for name in ("htdemucs", "stemd_roformer"):
    src = os.path.join(SRC, name + ".safetensors")
    if not os.path.exists(src):
        print(name, "not found, skipped"); continue
    w, meta = mx.load(src, return_metadata=True)
    dt = {str(v.dtype) for v in w.values()}
    out = {k: v.astype(mx.float16) for k, v in w.items()}
    mx.save_safetensors(os.path.join(DST, name + ".safetensors"), out, metadata=meta or None)
    print(name, len(w), "tensors", dt, "->", os.path.getsize(os.path.join(DST, name + ".safetensors")) // 2**20, "MB")
