#!/usr/bin/env python3
"""Generate SpotlightRS icons programmatically (original art, no downloads,
no copied Spotlight icon) — Gemini fix §5.

Outputs:
  crates/app/assets/app.ico            16/24/32/48/256 PNG frames
  crates/app/assets/app.rc             1 ICON "app.ico"
  crates/app/assets/magnifier_N.rgba   pre-rendered premultiplied BGRA,
                                       N in 22/28/32/44/64 (search box,
                                       stroke #5F6672, rounded caps)
Run once; outputs are committed in the repo.
"""
import io, struct
from pathlib import Path
from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "crates" / "app" / "assets"
SS = 8  # supersample factor for antialiasing

def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))

def draw_magnifier(size, color_top, color_bottom, stroke_frac=0.105):
    """Magnifier glyph on transparent bg, supersampled then downscaled."""
    s = size * SS
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    # ring centre/radius: glyph occupies most of the box, handle to SE
    cx, cy, r = s * 0.42, s * 0.42, s * 0.30
    stroke = max(2, round(s * stroke_frac))
    # gradient mask: draw glyph white, then colourise by vertical gradient
    mask = Image.new("L", (s, s), 0)
    d = ImageDraw.Draw(mask)
    d.ellipse([cx - r, cy - r, cx + r, cy + r], outline=255, width=stroke)
    hx0, hy0 = cx + r * 0.72, cy + r * 0.72
    hx1, hy1 = s * 0.86, s * 0.86
    d.line([hx0, hy0, hx1, hy1], fill=255, width=stroke)
    for (x, y) in [(hx0, hy0), (hx1, hy1)]:  # rounded caps
        d.ellipse([x - stroke / 2, y - stroke / 2, x + stroke / 2, y + stroke / 2], fill=255)
    grad = Image.new("RGBA", (s, s))
    gd = ImageDraw.Draw(grad)
    for y in range(s):
        gd.line([(0, y), (s, y)], fill=lerp(color_top, color_bottom, y / s) + (255,))
    img.paste(grad, (0, 0), mask)
    return img.resize((size, size), Image.LANCZOS)

def app_icon(size):
    """Light frosted rounded tile + blue-violet magnifier (matches UI)."""
    s = size * SS
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    # tile gradient via horizontal strips clipped by rounded rect mask
    mask = Image.new("L", (s, s), 0)
    md = ImageDraw.Draw(mask)
    inset = round(s * 0.03)
    md.rounded_rectangle([inset, inset, s - inset, s - inset],
                         radius=round(s * 0.22), fill=255)
    tile = Image.new("RGBA", (s, s))
    td = ImageDraw.Draw(tile)
    for y in range(s):
        td.line([(0, y), (s, y)],
                fill=lerp((255, 255, 255), (226, 232, 242), y / s) + (255,))
    img.paste(tile, (0, 0), mask)
    # subtle border
    d.rounded_rectangle([inset, inset, s - inset, s - inset],
                        radius=round(s * 0.22), outline=(196, 204, 218, 255),
                        width=max(1, round(s * 0.012)))
    glyph = draw_magnifier(size, (10, 132, 255), (94, 92, 230), stroke_frac=0.115)
    # glyph drawn at final size; paste scaled into supersampled tile
    glyph_big = glyph.resize((round(s * 0.78), round(s * 0.78)), Image.LANCZOS)
    off = round(s * 0.11)
    img.alpha_composite(glyph_big, (off, off))
    return img.resize((size, size), Image.LANCZOS)

def write_ico(path, images):
    """ICO with PNG-compressed frames (Vista+)."""
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries, blobs = b"", b""
    for img in images:
        buf = io.BytesIO()
        img.save(buf, format="PNG")
        data = buf.getvalue()
        w = img.width if img.width < 256 else 0
        h = img.height if img.height < 256 else 0
        entries += struct.pack("<BBBBHHII", w, h, 0, 0, 1, 32, len(data), offset)
        blobs += data
        offset += len(data)
    path.write_bytes(header + entries + blobs)

def write_premultiplied_bgra(path, img):
    px = img.convert("RGBA").load()
    out = bytearray()
    for y in range(img.height):
        for x in range(img.width):
            r, g, b, a = px[x, y]
            out += bytes((b * a // 255, g * a // 255, r * a // 255, a))
    path.write_bytes(bytes(out))

ASSETS.mkdir(parents=True, exist_ok=True)
write_ico(ASSETS / "app.ico", [app_icon(n) for n in (16, 24, 32, 48, 256)])
(ASSETS / "app.rc").write_text('1 ICON "app.ico"\n')
# Search-box magnifier: Gemini fix-2 §1 — 22x22 logical (matches 26px
# font cap height), stroke 2.0 logical round cap/join, glass circle
# diameter 13px, handle ~6px at 45°, color #5F6672. Masters
# 22/28/32/44/64 = 100/125/150/200/300% DPI, geometry scaled from 22.
def draw_search_magnifier(size, color=(0x5F, 0x66, 0x72)):
    s = size * SS
    k = s / 22.0  # logical -> supersampled px
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    mask = Image.new("L", (s, s), 0)
    d = ImageDraw.Draw(mask)
    cx = cy = 8.75 * k
    r = 6.5 * k  # circle diameter 13 logical
    stroke = max(2, round(2.0 * k))
    d.ellipse([cx - r, cy - r, cx + r, cy + r], outline=255, width=stroke)
    import math
    hx0 = cx + (r + stroke * 0.1) * math.cos(math.radians(45))
    hy0 = cy + (r + stroke * 0.1) * math.sin(math.radians(45))
    hx1 = hx0 + 6.0 * k * math.cos(math.radians(45))
    hy1 = hy0 + 6.0 * k * math.sin(math.radians(45))
    d.line([hx0, hy0, hx1, hy1], fill=255, width=stroke)
    for (x, y) in [(hx0, hy0), (hx1, hy1)]:  # rounded caps
        d.ellipse([x - stroke / 2, y - stroke / 2, x + stroke / 2, y + stroke / 2], fill=255)
    img.paste(color + (255,), (0, 0), mask)
    return img.resize((size, size), Image.LANCZOS)

for n in (22, 28, 32, 44, 64):
    glyph = draw_search_magnifier(n)
    write_premultiplied_bgra(ASSETS / f"magnifier_{n}.rgba", glyph)
    glyph.save(ASSETS / f"magnifier_{n}.png")  # preview/proof only
    # Accent variant for active/focused input (ChatGPT input stage 1):
    # magnifier accent #3478F6 when active, muted #5F6672 inactive.
    accent = draw_search_magnifier(n, color=(0x34, 0x78, 0xF6))
    write_premultiplied_bgra(ASSETS / f"magnifier_accent_{n}.rgba", accent)
    accent.save(ASSETS / f"magnifier_accent_{n}.png")
app_icon(256).save(ASSETS / "app-256.png")
print("icons written to", ASSETS)
