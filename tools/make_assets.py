"""Regenerates assets/: the app icon and the neutral sample watermark.

Needs Pillow and Windows' Bahnschrift + Segoe Script fonts:  python tools/make_assets.py
"""
import os
from PIL import Image, ImageDraw, ImageFont

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "assets")
FONTS = "C:/Windows/Fonts/"
INK = (200, 44, 40, 255)  # rubber-stamp red


def fit_font(draw, text, width, size=900):
    while size > 10:
        f = ImageFont.truetype(FONTS + "bahnschrift.ttf", size)
        f.set_variation_by_name("Bold Condensed")
        l, t, r, b = draw.textbbox((0, 0), text, font=f)
        if r - l <= width:
            return f, (l, t, r, b)
        size -= 4
    raise SystemExit("font too small")


def icon(n=1024):
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    m = n * 0.06
    d.rounded_rectangle([m, m, n - m, n - m], radius=n * 0.18, fill=INK)
    # inner stamp border
    b = n * 0.115
    d.rounded_rectangle([b, b, n - b, n - b], radius=n * 0.12, outline=(255, 255, 255, 255), width=int(n * 0.028))
    inner = n - 2 * b - n * 0.12
    lines = ["SUNNY", "STAMP"]
    fonts = [fit_font(d, t, inner) for t in lines]
    size = min(f[0].size for f in fonts)  # same size for both lines
    f = ImageFont.truetype(FONTS + "bahnschrift.ttf", size)
    f.set_variation_by_name("Bold Condensed")
    boxes = [d.textbbox((0, 0), t, font=f) for t in lines]
    heights = [bx[3] - bx[1] for bx in boxes]
    gap = n * 0.04
    total = sum(heights) + gap
    y = (n - total) / 2
    for t, bx, h in zip(lines, boxes, heights):
        w = bx[2] - bx[0]
        d.text(((n - w) / 2 - bx[0], y - bx[1]), t, font=f, fill=(255, 255, 255, 255))
        y += h + gap
    return img


def sample_watermark():
    """'Your Signature' in a script face, black on transparent (+ white twin)."""
    w, h = 3000, 960
    img = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    f = ImageFont.truetype(FONTS + "segoesc.ttf", 340)
    text = "Your Signature"
    l, t, r, b = d.textbbox((0, 0), text, font=f)
    x, y = (w - (r - l)) / 2 - l, (h - (b - t)) / 2 - t - 40
    d.text((x, y), text, font=f, fill=(0, 0, 0, 255))
    # a flourish underline
    d.line([(w * 0.12, h * 0.80), (w * 0.88, h * 0.76)], fill=(0, 0, 0, 255), width=14)
    white = Image.new("RGBA", (w, h), (255, 255, 255, 0))
    white.putalpha(img.getchannel("A"))
    return img, white


if __name__ == "__main__":
    os.makedirs(ROOT, exist_ok=True)
    ic = icon()
    ic.save(os.path.join(ROOT, "icon.png"))
    ic.save(os.path.join(ROOT, "icon.ico"), sizes=[(s, s) for s in (16, 24, 32, 48, 64, 128, 256)])
    ic.resize((256, 256), Image.LANCZOS).save(os.path.join(ROOT, "icon-256.png"))
    black, white = sample_watermark()
    black.save(os.path.join(ROOT, "sample-black.png"))
    white.save(os.path.join(ROOT, "sample-white.png"))
    print("assets written to", os.path.abspath(ROOT))
