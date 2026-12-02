"""Generates assets/pctemp.ico (and a PNG preview) — a thermometer on a dark tile.

Run: python3 assets/make_icon.py   (needs Pillow)
"""

from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).parent
S = 1024  # draw large, downsample for smooth edges

BG_TOP = (44, 46, 56)
BG_BOTTOM = (20, 20, 25)
GLASS = (232, 234, 240)
TUBE_IN = (30, 31, 38)
HOT_TOP = (255, 196, 80)
HOT_BOTTOM = (245, 80, 70)
TICK = (150, 150, 165)


def lerp(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def vertical_gradient(size, top, bottom):
    w, h = size
    grad = Image.new("RGBA", size)
    px = ImageDraw.Draw(grad)
    for y in range(h):
        px.line([(0, y), (w, y)], fill=lerp(top, bottom, y / max(1, h - 1)) + (255,))
    return grad


def draw(size: int = S, ticks: bool = True) -> Image.Image:
    k = size / S
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))

    # Rounded dark tile with subtle gradient.
    tile_mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(tile_mask).rounded_rectangle(
        [int(40 * k), int(40 * k), int(984 * k), int(984 * k)], radius=int(200 * k), fill=255
    )
    img.paste(vertical_gradient((size, size), BG_TOP, BG_BOTTOM), (0, 0), tile_mask)

    d = ImageDraw.Draw(img)
    cx = int(512 * k)

    # Thermometer glass (outer): stem + bulb.
    stem_w, bulb_r = 220 * k, 190 * k
    stem_top, bulb_cy = 150 * k, 700 * k
    d.rounded_rectangle([cx - stem_w / 2, stem_top, cx + stem_w / 2, bulb_cy], radius=stem_w / 2, fill=GLASS)
    d.ellipse([cx - bulb_r, bulb_cy - bulb_r, cx + bulb_r, bulb_cy + bulb_r], fill=GLASS)

    # Inner tube (empty part).
    in_w = 110 * k
    d.rounded_rectangle(
        [cx - in_w / 2, stem_top + 55 * k, cx + in_w / 2, bulb_cy], radius=in_w / 2, fill=TUBE_IN
    )

    # Mercury: gradient column + bulb.
    fill_top = 330 * k
    in_bulb_r = 130 * k
    merc_mask = Image.new("L", (size, size), 0)
    md = ImageDraw.Draw(merc_mask)
    md.rounded_rectangle([cx - in_w / 2, fill_top, cx + in_w / 2, bulb_cy], radius=in_w / 2, fill=255)
    md.ellipse([cx - in_bulb_r, bulb_cy - in_bulb_r, cx + in_bulb_r, bulb_cy + in_bulb_r], fill=255)
    merc = vertical_gradient((size, size), HOT_TOP, HOT_BOTTOM)
    img.paste(merc, (0, 0), merc_mask)

    # Highlight on bulb.
    hr = 38 * k
    hx, hy = cx - 55 * k, bulb_cy - 55 * k
    shine = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(shine).ellipse([hx - hr, hy - hr, hx + hr, hy + hr], fill=(255, 255, 255, 110))
    img = Image.alpha_composite(img, shine)
    d = ImageDraw.Draw(img)

    # Scale ticks to the right of the stem (skipped at tiny sizes).
    if ticks:
        x0 = cx + stem_w / 2 + 50 * k
        for i, y in enumerate(range(230, 560, 80)):
            length = 110 if i % 2 == 0 else 70
            d.rounded_rectangle(
                [x0, y * k - 14 * k, x0 + length * k, y * k + 14 * k], radius=14 * k, fill=TICK
            )
    return img


def main():
    big = draw()
    big.resize((256, 256), Image.LANCZOS).save(HERE / "pctemp.png")

    frames = []
    for n in (256, 128, 64, 48, 32, 24, 16):
        # Ticks become mush below 32px.
        frames.append(draw(S, ticks=n >= 32).resize((n, n), Image.LANCZOS))
    frames[0].save(HERE / "pctemp.ico", sizes=[f.size for f in frames], append_images=frames[1:])
    print("wrote", HERE / "pctemp.ico")


if __name__ == "__main__":
    main()
