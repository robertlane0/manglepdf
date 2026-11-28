#!/usr/bin/env python3
"""Make the independent-encoder payloads that tools/fixturegen/assets/ pins.

JPX, symbol-mode JBIG2 and progressive JPEG are impractical to encode in the generator, so
FINISH.md allows independent encoders (opj_compress, jbig2enc, Pillow). Their output is checked
in; fixturegen embeds it byte for byte, so `cargo xtask fixtures --check` needs none of these
tools. Re-run this only to change a payload, then update tools/fixturegen/assets/README.md.

Needs: python3 + numpy + Pillow, `opj_compress`, `opj_decompress`, `jbig2` (jbig2enc).
"""
import os, subprocess, sys, tempfile, hashlib
import numpy as np
from PIL import Image, ImageDraw, ImageFont

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "tools", "fixturegen", "assets")
os.makedirs(OUT, exist_ok=True)
tmp = tempfile.mkdtemp(prefix="fxassets")


def sh(*cmd):
    subprocess.run(cmd, check=True, capture_output=True)


def card(w, h, planes):
    """An asymmetric, smooth test card: x ramp, y ramp, a diagonal, and an off-centre block."""
    y, x = np.mgrid[0:h, 0:w]
    r = (x * 255 // max(w - 1, 1)).astype(np.int64)
    g = (y * 255 // max(h - 1, 1)).astype(np.int64)
    b = ((x + y) * 255 // max(w + h - 2, 1)).astype(np.int64)
    r[: h // 3, : w // 4] = 255; g[: h // 3, : w // 4] = 40; b[: h // 3, : w // 4] = 40   # red block, top-left
    chans = [r, g, b, (255 - g)]
    return np.stack(chans[:planes], axis=-1).astype(np.uint8)


def save(name, data):
    with open(os.path.join(OUT, name), "wb") as f:
        f.write(data)
    print(f"{name:28s} {len(data):6d} bytes  sha256 {hashlib.sha256(data).hexdigest()[:16]}")


def opj(src, name, *flags):
    dst = os.path.join(tmp, name)
    sh("opj_compress", "-i", src, "-o", dst, *flags)
    return open(dst, "rb").read()


# --- JPEG 2000 ---------------------------------------------------------------------------
rgb = card(64, 48, 3)
ppm = os.path.join(tmp, "rgb.ppm"); Image.fromarray(rgb, "RGB").save(ppm)
save("jpx_rgb8.j2k", opj(ppm, "a.j2k", "-n", "4"))                     # 5/3 reversible, RCT
save("jpx_rgb8_lossy.j2k", opj(ppm, "b.j2k", "-n", "4", "-I", "-r", "8"))  # 9/7 irreversible, ICT
save("jpx_rgb8.jp2", opj(ppm, "c.jp2", "-n", "4"))                     # with a JP2 wrapper (colr sRGB)

big = card(96, 64, 3)
ppm2 = os.path.join(tmp, "big.ppm"); Image.fromarray(big, "RGB").save(ppm2)
save("jpx_rgb8_tiles.j2k", opj(ppm2, "d.j2k", "-n", "3", "-t", "48,32"))   # 2 x 2 tiles

g16 = (card(64, 48, 3)[..., 0].astype(np.uint32) * 257 + (np.arange(64)[None, :] * 3)).clip(0, 65535).astype(np.uint16)
pgm16 = os.path.join(tmp, "g16.pgm")
with open(pgm16, "wb") as f:
    f.write(b"P5\n64 48\n65535\n" + g16.astype(">u2").tobytes())
save("jpx_gray16.j2k", opj(pgm16, "e.j2k", "-n", "4"))

gray8 = card(64, 48, 3)[..., 1]
pgm8 = os.path.join(tmp, "g8.pgm"); Image.fromarray(gray8, "L").save(pgm8)
save("jpx_gray8.jp2", opj(pgm8, "f.jp2", "-n", "4"))                   # JP2 with colr greyscale

idx = (card(64, 48, 3)[..., 0] // 16).astype(np.uint8)                 # 16 palette indices
pgmi = os.path.join(tmp, "idx.pgm"); Image.fromarray(idx, "L").save(pgmi)
save("jpx_index8.j2k", opj(pgmi, "g.j2k", "-n", "4"))

rgba = card(64, 48, 4)
png4 = os.path.join(tmp, "rgba.png"); Image.fromarray(rgba, "RGBA").save(png4)
save("jpx_rgba8.j2k", opj(png4, "h.j2k", "-n", "4"))                   # 4 components; JP2 boxes added by fixturegen

# Four components read as C, M, Y, K, with K kept moderate so the CMYK conversion is visible.
cmyk = card(64, 48, 4)
yy, xx = np.mgrid[0:48, 0:64]
cmyk[..., 3] = (80 * (xx + yy) // (64 + 48 - 2)).astype(np.uint8)
png_c = os.path.join(tmp, "cmyk.png"); Image.fromarray(cmyk, "RGBA").save(png_c)
save("jpx_cmyk8.j2k", opj(png_c, "i.j2k", "-n", "4"))

# Round trip: the lossless ones must come back exactly, or the payload is not what it claims.
for name, ref in (("jpx_rgb8.j2k", rgb), ("jpx_rgb8_tiles.j2k", big)):
    out = os.path.join(tmp, "rt.ppm")
    sh("opj_decompress", "-i", os.path.join(OUT, name), "-o", out)
    got = np.asarray(Image.open(out).convert("RGB"))
    assert np.array_equal(got, ref), f"{name} does not round-trip"
print("lossless JPX payloads round-trip exactly")

# --- progressive JPEG (Pillow / libjpeg) ---------------------------------------------------
import io
b = io.BytesIO(); Image.fromarray(card(64, 64, 3), "RGB").save(b, "JPEG", quality=90, progressive=True, subsampling=2)
save("jpeg_progressive_rgb.jpg", b.getvalue())

# --- JBIG2 (jbig2enc): symbol dictionary + text region, split into globals and page --------
font = None
for cand in ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf"):
    if os.path.exists(cand):
        font = ImageFont.truetype(cand, 26); break
if font is None:
    font = ImageFont.load_default(26)
im = Image.new("L", (480, 150), 255); d = ImageDraw.Draw(im)
for i, line in enumerate(("ABBA CABBAGE BEEF", "FACE DEAF BAGGAGE", "AGE FED A CAB BAG")):
    d.text((10, 8 + i * 44), line, fill=0, font=font)
bw = im.point(lambda v: 255 if v > 140 else 0, "1")
png = os.path.join(tmp, "text.png"); bw.save(png)
base = os.path.join(tmp, "sym")
sh("jbig2", "-s", "-p", "-b", base, png)
save("jbig2_symbols_globals.jb2", open(base + ".sym", "rb").read())
save("jbig2_symbols_page.jb2", open(base + ".0000", "rb").read())
bw.save(os.path.join(OUT, "jbig2_symbols_reference.png"))               # what a correct decode must equal
print("reference bitmap", bw.size)
