"""Full-bleed square art -> ../leoview.ico: rounded corners, every size Windows asks for.

Usage: python build_ico.py app.png [check.png]
"""
import sys
from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter

SIZES = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256]
art = Image.open(sys.argv[1]).convert("RGB")
side = min(art.size)
art = art.crop(((art.width - side) // 2, (art.height - side) // 2, (art.width + side) // 2, (art.height + side) // 2)).resize((1024, 1024), Image.LANCZOS)
mask = Image.new("L", (4096, 4096))
ImageDraw.Draw(mask).rounded_rectangle((0, 0, 4095, 4095), 4096 * 0.22, 255)
art.putalpha(mask.resize((1024, 1024), Image.LANCZOS))

def at(n):
    out = art.resize((n, n), Image.LANCZOS)
    return out.filter(ImageFilter.UnsharpMask(0.6, 60, 0)) if n <= 48 else out

frames = [at(n) for n in SIZES]
frames[-1].save(Path(__file__).parent.parent / "leoview.ico", sizes=[(n, n) for n in SIZES], append_images=frames[:-1])
if len(sys.argv) > 2:
    sheet = Image.new("RGB", (900, 560), (240, 240, 240))
    sheet.paste((32, 32, 34), (0, 280, 900, 560))
    for y in (12, 292):
        x = 12
        for f in reversed(frames):
            sheet.paste(f, (x, y), f)
            x += f.width + 12
    sheet.save(sys.argv[2])
