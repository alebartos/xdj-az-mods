"""Builds the Neural Engine model of the "Neural" profile: the htdemucs network (without STFT and
normalisation, which the app computes itself) as a compiled Core ML f16 model.

    python3.12 -m venv ane && ane/bin/pip install torch==2.7.0 coremltools==9.0 demucs==4.1.0
    ane/bin/python stems-app/tools/ane_model.py [out.mlmodelc] [htdemucs weights .th]

out defaults to stems-app/models/htdemucs_ane.mlmodelc. Without a weights file, demucs downloads
the official one. Several layers are rewritten because their converted form is wrong or noisy on
the Neural Engine, which computes in f16; the maths is the same as the original network."""
import os, sys, tempfile, warnings
from fractions import Fraction

import coremltools as ct
import torch
from torch import nn

warnings.filterwarnings("ignore")
SEG = int(Fraction(39, 5) * 44100)  # 343980 samples, 7.8 s


def load(path):
    if path is None:
        from demucs.pretrained import get_model
        m = get_model("htdemucs")
        return getattr(m, "models", [m])[0].float().eval()
    p = torch.load(path, map_location="cpu", weights_only=False)  # a pickle: only open files you trust
    m = p["klass"](*p["args"], **p["kwargs"])
    m.load_state_dict({k: v.float() for k, v in p["state"].items()})
    return m.eval()


def fixed_positions(m):
    """Position sines and cosines as f32 constants: computed at run time in f16 their argument
    (up to 1344) rounds to whole numbers and the embedding becomes noise."""
    import demucs.transformer as dt
    t, dim = m.crosstransformer, m.crosstransformer.norm_in.normalized_shape[0]
    two = dt.create_2d_sin_embedding(dim, 8, 336, "cpu", t.max_period).clone()
    one = t._get_pos_embedding(1344, 1, dim, "cpu").clone()
    dt.create_2d_sin_embedding = lambda *a, **k: two
    t._get_pos_embedding = lambda *a, **k: one


def norm(x, dims):
    """Zero mean, unit deviation over `dims`. Divided by the peak first, so no square overflows f16."""
    def mean(v):
        for d in dims:  # one axis at a time: short sums
            v = v.mean(d, keepdim=True)
        return v
    top = x.abs()
    for d in dims:
        top = top.amax(d, keepdim=True)
    z = x / (top + 1e-4)
    z = z - mean(z)
    return z / torch.sqrt(mean(z * z) + 1e-6)


def glu(a, b):
    """a * sigmoid(b) as a division: the Neural Engine's sigmoid is inaccurate on small values."""
    return a / (1 + torch.exp(-b))


class Norm(nn.Module):
    """GroupNorm(1) on [B,C,T], or on [B,T,C] with `last`."""

    def __init__(self, g, last=False):
        super().__init__()
        shape = (1, 1, -1) if last else (1, -1, 1)
        self.w, self.b = nn.Parameter(g.weight.reshape(shape)), nn.Parameter(g.bias.reshape(shape))

    def forward(self, x):
        return norm(x, (1, 2)) * self.w + self.b


class Glu(nn.Module):
    def forward(self, x):
        return glu(*x.chunk(2, 1))


class Up4(nn.Module):
    """ConvTranspose1d(kernel 8, stride 4) as a 2-tap conv plus a reorder: y[4t+j] = W[j] x[t] + W[j+4] x[t-1].
    The original op gives wrong output on the Neural Engine."""

    def __init__(self, c):
        super().__init__()
        w = c.weight  # [in, out, 8]
        i, self.o, _ = w.shape
        k = torch.stack([w[:, :, 4:], w[:, :, :4]], -1)  # [in, out, 4, 2]
        self.w = nn.Parameter(k.permute(1, 2, 0, 3).reshape(self.o * 4, i, 2).contiguous())
        self.b = nn.Parameter(c.bias.repeat_interleave(4))

    def forward(self, x):
        y = nn.functional.conv1d(x, self.w, self.b, padding=1)
        return y.reshape(1, self.o, 4, -1).transpose(2, 3).reshape(1, self.o, -1)


class Attention(nn.Module):
    """nn.MultiheadAttention spelled out: the converted original is noise on the Neural Engine."""

    def __init__(self, a):
        super().__init__()
        self.h, self.e = a.num_heads, a.embed_dim
        self.w, self.b, self.out = a.in_proj_weight, a.in_proj_bias, a.out_proj

    def forward(self, q, k, v, **_):
        e, d = self.e, self.e // self.h
        q, k, v = (nn.functional.linear(t, self.w[i * e:(i + 1) * e], self.b[i * e:(i + 1) * e]) for i, t in enumerate((q, k, v)))
        q, k, v = (t.reshape(1, -1, self.h, d).transpose(1, 2) for t in (q, k, v))
        o = torch.matmul(torch.softmax(torch.matmul(q * d ** -0.5, k.transpose(2, 3)), -1), v)
        return self.out(o.transpose(1, 2).reshape(1, -1, e)), None


class DConv2d(nn.Module):
    """The frequency branch's DConv directly on [B,C,F,T], not on a batch of F rows."""

    def __init__(self, d):
        super().__init__()
        self.layers = d.layers

    def forward(self, x):
        for c1, g1, act, c2, g2, _, scale in self.layers:
            y = nn.functional.conv2d(x, c1.weight[:, :, None], c1.bias, padding=(0, c1.padding[0]), dilation=(1, c1.dilation[0]))
            y = act(norm(y, (1, 3)) * g1.weight[:, None, None] + g1.bias[:, None, None])
            y = nn.functional.conv2d(y, c2.weight[:, :, None], c2.bias)
            y = norm(y, (1, 3)) * g2.weight[:, None, None] + g2.bias[:, None, None]
            x = x + scale.scale[:, None, None] * glu(*y.chunk(2, 1))
        return x


def enc_forward(e, x, inject=None):
    y = e.conv(x)
    if inject is not None:
        y = y + (inject[:, :, None] if inject.dim() == 3 else inject)
    y = e.d2(nn.functional.gelu(e.norm1(y)))
    return glu(*e.norm2(e.rewrite(y)).chunk(2, 1))


def dec_forward(d, x, skip, length):
    y = d.d2(glu(*d.norm1(d.rewrite(x + skip)).chunk(2, 1)))
    z = d.norm2(d.conv_tr(y))
    if d.pad:
        z = z[..., d.pad:-d.pad, :]
    return (z if d.last else nn.functional.gelu(z)), y


def tenc_forward(e, x, inject=None):
    r = int(x.shape[-1]) % e.stride
    if r:
        x = nn.functional.pad(x, (0, e.stride - r))
    y = e.dconv(nn.functional.gelu(e.norm1(e.conv(x))))
    return glu(*e.norm2(e.rewrite(y)).chunk(2, 1))


def tdec_forward(d, x, skip, length):
    y = d.dconv(glu(*d.norm1(d.rewrite(x + skip)).chunk(2, 1)))
    z = d.norm2(d.conv_tr(y))[..., d.pad:d.pad + length]
    return (z if d.last else nn.functional.gelu(z)), y


def rewrite(m):
    fixed_positions(m)
    for layers in (m.crosstransformer.layers, m.crosstransformer.layers_t):
        for l in layers:
            for n in ("self_attn", "cross_attn"):
                if hasattr(l, n):
                    setattr(l, n, Attention(getattr(l, n)))
            if l.norm_out:
                l.norm_out = Norm(l.norm_out, last=True)
    for group, fwd in ((m.encoder, enc_forward), (m.decoder, dec_forward)):
        for e in group:
            e.d2 = DConv2d(e.dconv)
            e.forward = fwd.__get__(e)
    for group, fwd in ((m.tencoder, tenc_forward), (m.tdecoder, tdec_forward)):
        for e in group:
            assert not e.empty
            for l in e.dconv.layers:
                for i, sub in enumerate(l):
                    if isinstance(sub, nn.GroupNorm):
                        l[i] = Norm(sub)
                    elif isinstance(sub, nn.GLU):
                        l[i] = Glu()
            if hasattr(e, "conv_tr"):
                e.conv_tr = Up4(e.conv_tr)
            e.forward = fwd.__get__(e)
    return m


class Core(nn.Module):
    """HTDemucs.forward between the two normalisations and the two denormalisations."""

    def __init__(self, m):
        super().__init__()
        self.m = m

    def forward(self, x, xt):
        m = self.m
        saved, saved_t, le, let = [], [], [], []
        for i, enc in enumerate(m.encoder):
            le.append(int(x.shape[-1]))
            if i < len(m.tencoder):
                let.append(int(xt.shape[-1]))
                xt = m.tencoder[i](xt)
                saved_t.append(xt)
            x = enc(x)
            if i == 0:
                x = x + m.freq_emb_scale * m.freq_emb(torch.arange(int(x.shape[-2]))).t()[None, :, :, None]
            saved.append(x)
        b, c, f, t = (int(v) for v in x.shape)
        x = m.channel_upsampler(x.reshape(b, c, f * t)).reshape(b, -1, f, t)
        x, xt = m.crosstransformer(x, m.channel_upsampler_t(xt))
        x = m.channel_downsampler(x.reshape(b, -1, f * t)).reshape(b, c, f, t)
        xt = m.channel_downsampler_t(xt)
        off = m.depth - len(m.tdecoder)
        for i, dec in enumerate(m.decoder):
            x, _ = dec(x, saved.pop(), le.pop())
            if i >= off:
                xt = m.tdecoder[i - off](xt, saved_t.pop(), let.pop())[0]
        return x, xt


def main():
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(here, "models", "htdemucs_ane.mlmodelc")
    if os.path.exists(out):
        sys.exit(f"{out} already exists")
    torch.backends.mha.set_fastpath_enabled(False)  # its native op cannot be converted
    torch.set_grad_enabled(False)
    torch.manual_seed(0)
    m = load(sys.argv[2] if len(sys.argv) > 2 else None)
    mix = torch.randn(1, 2, SEG) * 0.1
    mag = m._magnitude(m._spec(mix))
    mean, std, mt, st = mag.mean(), mag.std(), mix.mean(), mix.std()
    x, xt = (mag - mean) / (1e-5 + std), (mix - mt) / (1e-5 + st)
    whole = m(mix)
    core = Core(rewrite(m))
    y, yt = core(x, xt)
    y = m._ispec(m._mask(m._spec(mix), y.view(1, 4, -1, 2048, 336) * std + mean), SEG)
    err = 10 * torch.log10((whole ** 2).mean() / ((y + yt.view(1, 4, -1, SEG) * st + mt - whole) ** 2).mean()).item()
    print(f"rewritten network vs original: {err:.0f} dB", flush=True)
    if err < 45:
        sys.exit("the rewritten network does not match the original")
    traced = torch.jit.trace(core, (x, xt), check_trace=False)
    ml = ct.convert(traced, inputs=[ct.TensorType("x", x.shape), ct.TensorType("xt", xt.shape)],
                    outputs=[ct.TensorType("y"), ct.TensorType("yt")], minimum_deployment_target=ct.target.macOS14,
                    compute_precision=ct.precision.FLOAT16, skip_model_load=True)
    os.makedirs(os.path.dirname(os.path.abspath(out)), exist_ok=True)
    with tempfile.TemporaryDirectory() as d:
        ml.save(d + "/m.mlpackage")
        ct.utils.compile_model(d + "/m.mlpackage", out)
    print("written", out)


if __name__ == "__main__":
    main()
