"""Gemini sheet (black + gold line icons on white, 6 x 5) -> ../icons.png.

Red = how much of the main colour covers a pixel, green = how much of the accent.
LeoView tints both itself, so one sheet serves normal, active and dimmed icons.
Usage: python build.py sheet.png [check.png]
"""
import sys
from pathlib import Path
import numpy as np
from PIL import Image

COLS, ROWS, CELL, FILL = 6, 5, 96, 0.92
here = Path(__file__).parent
rgb = np.asarray(Image.open(sys.argv[1]).convert("RGB")).astype(np.float32) / 255

# White paper, black ink and gold (R 1, B 0): red falls only with ink, blue falls with both.
clean = lambda v: np.clip((v - 0.06) / 0.86, 0, 1)
ink = clean(1 - rgb[..., 0])
both = clean(1 - rgb[..., 2])
gold = np.clip(both - ink, 0, 1)
gold[gold < 0.12] = 0
cover = np.maximum(ink, both)

def cuts(ink, n):
    """Where to cut: the middle of the n - 1 widest empty bands between icons."""
    at = np.where(ink)[0]
    gaps = sorted(range(len(at) - 1), key=lambda i: at[i] - at[i + 1])[: n - 1]
    return [0] + sorted((at[i] + at[i + 1]) // 2 for i in gaps) + [len(ink)]

xcut, ycut = cuts((cover > 0.3).any(0), COLS), cuts((cover > 0.3).any(1), ROWS)
cells = []
for k in range(COLS * ROWS):
    c, r = k % COLS, k // COLS
    x0, x1, y0, y1 = xcut[c], xcut[c + 1], ycut[r], ycut[r + 1]
    part = cover[y0:y1, x0:x1] > 0.3
    ys, xs = np.where(part)
    assert len(ys), f"icon {k} is empty"
    edge = part[:2].any() or part[-2:].any() or part[:, :2].any() or part[:, -2:].any()
    if edge:
        print(f"icon {k}: ink touches the edge of its cell")
    cells.append((x0 + xs.min(), y0 + ys.min(), x0 + xs.max() + 1, y0 + ys.max() + 1))

# One scale for all, so line thickness stays equal; each icon is centred in its cell.
big = max(max(b[2] - b[0], b[3] - b[1]) for b in cells)
side = int(np.ceil(big / FILL))
print("largest icon", big, "px, cell", side, "px")
out = Image.new("RGB", (COLS * CELL, ROWS * CELL))
two = Image.fromarray((np.dstack([ink, gold, ink * 0]) * 255).astype(np.uint8))
for k, (l, t, r, b) in enumerate(cells):
    x, y = round((l + r - side) / 2), round((t + b - side) / 2)
    # Neighbours must not leak in: paste only this icon's own box.
    cell = Image.new("RGB", (side, side))
    cell.paste(two.crop((l, t, r, b)), (l - x, t - y))
    out.paste(cell.resize((CELL, CELL), Image.LANCZOS), (k % COLS * CELL, k // COLS * CELL))
out.save(here.parent / "icons.png", optimize=True)
print("icons.png", (here.parent / "icons.png").stat().st_size, "bytes")

if len(sys.argv) > 2:  # preview: white + gold on the toolbar's dark, big and at real size
    a = np.asarray(out).astype(np.float32) / 255
    def tint(a):
        bg, fg, hi = (np.array(c, np.float32) for c in ((24, 25, 28), (236, 236, 238), (255, 205, 0)))
        o = bg * (1 - a[..., :1]) + fg * a[..., :1]
        return Image.fromarray((o * (1 - a[..., 1:2]) + hi * a[..., 1:2]).astype(np.uint8))
    small = [out.resize((COLS * n, ROWS * n), Image.LANCZOS) for n in (40, 20)]
    sheet = Image.new("RGB", (COLS * CELL + COLS * 40 + 40, ROWS * CELL), (24, 25, 28))
    sheet.paste(tint(a), (0, 0))
    for y, s in ((0, small[0]), (240, small[1])):
        sheet.paste(tint(np.asarray(s).astype(np.float32) / 255), (COLS * CELL + 20, y))
    sheet.save(sys.argv[2])
