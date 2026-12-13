"""Generates assets/pctemp.ico (and a PNG preview): a thermometer inside the cat-head
outline that the kat* apps (katdown, katnotes, katTasks, katMusic) use for their icons.

Run: python3 assets/make_icon.py   (needs Pillow)
"""

from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).parent
S = 1024  # draw large, downsample for smooth edges

# Frame, as in the kat* appicon.svg files.
TILE = (26, 27, 38)  # #1a1b26
CAT = (109, 40, 217)  # #6d28d9
CAT_STROKE = 26

# Thermometer.
GLASS = (232, 234, 240)
TUBE_IN = (30, 31, 38)
HOT_TOP = (255, 196, 80)
HOT_BOTTOM = (245, 80, 70)
TICK = (150, 150, 165)

# Cat head, in the 1024 viewBox of appicon.svg: M, then lines (2 values) and cubics (6).
CAT_START = (512, 846)
CAT_PATH = [
    (330, 846, 208, 756, 208, 606),
    (208, 520, 230, 452, 262, 404),
    (248, 196),  # left ear tip
    (420, 312),
    (450, 304, 480, 300, 512, 300),
    (544, 300, 574, 304, 604, 312),
    (776, 196),  # right ear tip
    (762, 404),
    (794, 452, 816, 520, 816, 606),
    (816, 756, 694, 846, 512, 846),
]


def lerp(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def vertical_gradient(size, top, bottom, y0=0, y1=None):
    """Gradient from `top` at y0 to `bottom` at y1 (clamped outside)."""
    w, h = size
    y1 = h - 1 if y1 is None else y1
    grad = Image.new("RGBA", size)
    px = ImageDraw.Draw(grad)
    for y in range(h):
        t = min(1, max(0, (y - y0) / max(1, y1 - y0)))
        px.line([(0, y), (w, y)], fill=lerp(top, bottom, t) + (255,))
    return grad


def cat_points(k, steps=48):
    """The cat path flattened to a polygon, scaled by k."""
    pts, cur = [CAT_START], CAT_START
    for seg in CAT_PATH:
        if len(seg) == 2:
            cur = seg
            pts.append(cur)
            continue
        (x0, y0), (x1, y1), (x2, y2), (x3, y3) = cur, seg[0:2], seg[2:4], seg[4:6]
        for i in range(1, steps + 1):
            t = i / steps
            u = 1 - t
            pts.append((u**3 * x0 + 3 * u * u * t * x1 + 3 * u * t * t * x2 + t**3 * x3,
                        u**3 * y0 + 3 * u * u * t * y1 + 3 * u * t * t * y2 + t**3 * y3))
        cur = seg[4:6]
    return [(x * k, y * k) for x, y in pts]


def draw_thermometer(img, k, cx, stem_top, scale, ticks):
    """The original PC Temp thermometer, `scale` times its old size, stem top at `stem_top`."""
    d = ImageDraw.Draw(img)
    u = k * scale
    stem_w, bulb_r = 220 * u, 190 * u
    bulb_cy = stem_top + 550 * u
    d.rounded_rectangle([cx - stem_w / 2, stem_top, cx + stem_w / 2, bulb_cy], radius=stem_w / 2, fill=GLASS)
    d.ellipse([cx - bulb_r, bulb_cy - bulb_r, cx + bulb_r, bulb_cy + bulb_r], fill=GLASS)

    # Inner tube (empty part).
    in_w = 110 * u
    d.rounded_rectangle([cx - in_w / 2, stem_top + 55 * u, cx + in_w / 2, bulb_cy], radius=in_w / 2, fill=TUBE_IN)

    # Mercury: gradient column + bulb.
    fill_top = stem_top + 180 * u
    in_bulb_r = 130 * u
    size = img.size
    mask = Image.new("L", size, 0)
    md = ImageDraw.Draw(mask)
    md.rounded_rectangle([cx - in_w / 2, fill_top, cx + in_w / 2, bulb_cy], radius=in_w / 2, fill=255)
    md.ellipse([cx - in_bulb_r, bulb_cy - in_bulb_r, cx + in_bulb_r, bulb_cy + in_bulb_r], fill=255)
    img.paste(vertical_gradient(size, HOT_TOP, HOT_BOTTOM, int(fill_top), int(bulb_cy + in_bulb_r)), (0, 0), mask)

    # Highlight on the bulb.
    hr = 38 * u
    hx, hy = cx - 55 * u, bulb_cy - 55 * u
    shine = Image.new("RGBA", size, (0, 0, 0, 0))
    ImageDraw.Draw(shine).ellipse([hx - hr, hy - hr, hx + hr, hy + hr], fill=(255, 255, 255, 110))
    img.alpha_composite(shine)

    # Scale ticks to the right of the stem.
    if ticks:
        d = ImageDraw.Draw(img)
        x0 = cx + stem_w / 2 + 40 * u
        for i in range(4):
            y = stem_top + (80 + 80 * i) * u
            length = (100 if i % 2 == 0 else 64) * u
            d.rounded_rectangle([x0, y - 13 * u, x0 + length, y + 13 * u], radius=13 * u, fill=TICK)


def draw(size: int = S, small: bool = False) -> Image.Image:
    """`small`: thicker outline and no ticks, for 32 px and below."""
    k = size / S
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)

    # Dark rounded tile, as in the kat* icons.
    d.rounded_rectangle([64 * k, 64 * k, 960 * k, 960 * k], radius=200 * k, fill=TILE)

    # Cat head outline.
    pts = cat_points(k)
    stroke = (54 if small else CAT_STROKE) * k
    d.line(pts + [pts[1]], fill=CAT, width=round(stroke), joint="curve")

    # Thermometer in the face, nudged left when ticks sit on its right.
    scale = 0.6 if small else 0.55
    cx = (512 if small else 488) * k
    draw_thermometer(img, k, cx, 352 * k if small else 370 * k, scale, ticks=not small)
    return img


def main():
    big = draw()
    big.resize((256, 256), Image.Resampling.LANCZOS).save(HERE / "pctemp.png")

    frames = []
    for n in (256, 128, 64, 48, 32, 24, 16):
        frames.append(draw(S, small=n <= 32).resize((n, n), Image.Resampling.LANCZOS))
    frames[0].save(HERE / "pctemp.ico", sizes=[f.size for f in frames], append_images=frames[1:])
    print("wrote", HERE / "pctemp.ico")


if __name__ == "__main__":
    main()
