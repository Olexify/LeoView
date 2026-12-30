"""Draws the icons in types.txt: <TAG>.ico is the file icon, <TAG>_tag.ico is what Explorer lays over a thumbnail.
python assets/types/build.py [check.png]"""
import os, sys
from PIL import Image, ImageDraw, ImageFont
HERE = os.path.dirname(os.path.abspath(__file__)); S = 8  # drawn 8 times bigger, then reduced
FONT = "C:/Windows/Fonts/segoeuib.ttf"
# Below 32 px a real font turns to mush: 3 x 5 pixel letters, whole pixels only.
TINY = {c: [int(r, 2) for r in g.split()] for c, g in {
 "A":"010 101 111 101 101","B":"110 101 110 101 110","C":"011 100 100 100 011","D":"110 101 101 101 110","E":"111 100 110 100 111","F":"111 100 110 100 100",
 "G":"011 100 101 101 011","H":"101 101 111 101 101","I":"111 010 010 010 111","J":"001 001 001 101 010","K":"101 101 110 101 101","M":"101 111 111 101 101",
 "N":"111 101 101 101 101","O":"111 101 101 101 111","P":"110 101 110 100 100","Q":"111 101 101 111 001","R":"110 101 110 101 101","S":"011 100 010 001 110",
 "L":"100 100 100 100 111","U":"101 101 101 101 111","Y":"101 101 010 010 010","T":"111 010 010 010 010","V":"101 101 101 101 010","W":"101 101 111 111 101","X":"101 101 010 101 101","2":"110 001 010 100 111","3":"110 001 010 001 110","4":"101 101 111 001 001","Z":"111 001 010 100 111","0":"111 101 101 101 111","1":"010 110 010 010 111","5":"111 100 110 001 110"}.items()}
rgb = lambda h: tuple(int(h[i:i + 2], 16) for i in (0, 2, 4))
mix = lambda a, b, k: tuple(round(x + (y - x) * k) for x, y in zip(a, b))

def label(d, tag, box, tall):
    """White tag text centred in box, as large as fits."""
    x0, y0, x1, y1 = box; size = int(tall)
    while True:
        f = ImageFont.truetype(FONT, size); l, t, r, b = d.textbbox((0, 0), tag, font=f)
        if r - l <= x1 - x0: break
        size -= 1
    d.text(((x0 + x1 - l - r) / 2, (y0 + y1 - t - b) / 2), tag, font=f, fill="white")

def tiny(im, tag, x, y, k):
    for i, c in enumerate(tag):
        for r, row in enumerate(TINY[c]):
            for q in range(3):
                if row >> (2 - q) & 1:
                    im.paste((255, 255, 255, 255), (x + (i * 4 + q) * k, y + r * k, x + (i * 4 + q + 1) * k, y + (r + 1) * k))

def play(d, x, y, r, col):  # the triangle's middle sits a bit left of its box's middle
    d.polygon([(x - r * .5, y - r * .87), (x - r * .5, y + r * .87), (x + r, y)], fill=col)

def note(d, x, y, r, col):
    d.polygon([(x - r * .45, y - r * .7), (x + r * .85, y - r), (x + r * .85, y - r * .55), (x - r * .45, y - r * .25)], fill=col)
    for u, v in ((-.45, .65), (.85, .35)):
        d.rectangle((x + r * (u - .2), y - r * .6, x + r * u, y + r * v), fill=col); d.ellipse((x + r * (u - .75), y + r * (v - .28), x + r * u, y + r * (v + .28)), fill=col)

def file_icon(tag, col, kind, n):
    c = rgb(col)
    if n < 32:  # one coloured tile: a sign above, the tag below
        im = Image.new("RGBA", (n * S, n * S)); d = ImageDraw.Draw(im); d.rounded_rectangle((0, 0, n * S - 1, n * S - 1), n * S * .16, fill=c + (255,))
        w = n * S; top = (n - 7) * S
        if kind == "video": play(d, w * .48, top * .53, top * .36, "white")
        elif kind == "music": note(d, w * .5, top * .52, top * .4, "white")
        else: d.polygon([(w * .16, top * .92), (w * .42, top * .3), (w * .58, top * .62), (w * .68, top * .48), (w * .86, top * .92)], fill="white"); d.ellipse((w * .66, top * .1, w * .82, top * .1 + w * .16), fill="white")
        im = im.resize((n, n), Image.LANCZOS); tiny(im, tag, (n - len(tag) * 4 + 1) // 2, n - 6, 1); return im
    w = n * S; im = Image.new("RGBA", (w, w)); d = ImageDraw.Draw(im)
    l, r, t, b = w * .12, w * .88, w * .03, w * .97; fold = w * .2; dark, edge = (30, 32, 37, 255), (92, 96, 106, 255)
    page = Image.new("L", (w, w)); p = ImageDraw.Draw(page); p.rounded_rectangle((l, t, r, b), w * .07, fill=255); p.polygon([(r - fold, 0), (w, 0), (w, t + fold), (r, t + fold)], fill=0)
    im.paste(edge, (0, 0, w, w), page); g = max(S, w * .012)
    inner = Image.new("L", (w, w)); p = ImageDraw.Draw(inner); p.rounded_rectangle((l + g, t + g, r - g, b - g), w * .06, fill=255); p.polygon([(r - fold - g * .4, 0), (w, 0), (w, t + fold + g * .4)], fill=0)
    im.paste(dark, (0, 0, w, w), inner)
    band = Image.new("RGBA", (w, w)); q = ImageDraw.Draw(band); q.rectangle((0, w * .64, w, w), fill=c + (255,)); im.paste(band, (0, 0), Image.composite(band.getchannel("A"), Image.new("L", (w, w)), page))
    d.polygon([(r - fold, t), (r - fold, t + fold), (r, t + fold)], fill=mix(c, (255, 255, 255), .35) + (255,))
    light = mix(c, (255, 255, 255), .25); mid = w * .5
    if kind == "video":
        R = w * .165; y = w * .39; d.ellipse((mid - R, y - R, mid + R, y + R), fill=c + (255,)); play(d, mid, y, R * .52, "white")
    elif kind == "music": note(d, mid, w * .39, w * .17, light + (255,))
    else:
        d.polygon([(w * .2, w * .58), (w * .4, w * .29), (w * .53, w * .47), (w * .61, w * .38), (w * .8, w * .58)], fill=light + (255,)); d.ellipse((w * .5, w * .16, w * .61, w * .27), fill=(255, 205, 0, 255))
    label(d, tag, (l + w * .06, w * .645, r - w * .06, b), w * .3)
    return im.resize((n, n), Image.LANCZOS)

def tag_icon(tag, col, kind, n):
    w = n * S; im = Image.new("RGBA", (w, w)); d = ImageDraw.Draw(im); c = rgb(col) + (255,); top = w * (.56 if n >= 32 else .5)
    if n < 24: top = (n - 8) * S
    d.rounded_rectangle((0, top, w - 1, w - 1), w * .12, fill=(255, 255, 255, 255)); e = max(S * .6, w * .025); d.rounded_rectangle((e, top + e, w - 1 - e, w - 1 - e), w * .1, fill=c)
    if kind != "picture":
        R = top * .44; x, y = w * .5, top * .47; d.ellipse((x - R, y - R, x + R, y + R), fill=(255, 255, 255, 255)); R -= e; d.ellipse((x - R, y - R, x + R, y + R), fill=(20, 21, 24, 255)); play(d, x, y, R * .55, "white") if kind == "video" else note(d, x, y, R * .55, "white")
    if n >= 32: label(d, tag, (w * .07, top, w * .93, w), w * .42)
    im = im.resize((n, n), Image.LANCZOS)
    if n < 32: k = 1; tiny(im, tag, (n - len(tag) * 4 + 1) // 2, (round(top / S) + n - 5) // 2, k)
    return im

def save(f, draw, sizes):
    ims = [draw(n) for n in sizes]; ims[-1].save(f, sizes=[(n, n) for n in sizes], append_images=ims[:-1])

if __name__ == "__main__":
    T = [l.split() for l in open(f"{HERE}/types.txt") if l.strip() and l[0] != "#"]
    for tag, col, kind, *_ in T:
        save(f"{HERE}/{tag}.ico", lambda n: file_icon(tag, col, kind, n), (16, 20, 24, 32, 48, 256)); save(f"{HERE}/{tag}_tag.ico", lambda n: tag_icon(tag, col, kind, n), (16, 24, 32, 48))
    if len(sys.argv) > 1:
        W = 13; sheet = Image.new("RGB", (W * 112, -(-len(T) // W) * 200), "white"); ImageDraw.Draw(sheet).rectangle((0, sheet.height // 2 // 200 * 200, sheet.width, sheet.height), fill=(32, 32, 32))
        for i, (tag, col, kind, *_) in enumerate(T):
            x, y = i % W * 112 + 8, i // W * 200 + 8
            for im, at in ((file_icon(tag, col, kind, 96), (0, 0)), (file_icon(tag, col, kind, 48), (0, 104)), (file_icon(tag, col, kind, 16), (52, 104)), (file_icon(tag, col, kind, 32), (70, 104)), (tag_icon(tag, col, kind, 32), (0, 156)), (tag_icon(tag, col, kind, 48), (40, 142))): sheet.paste(im, (x + at[0], y + at[1]), im)
        sheet.save(sys.argv[1])
