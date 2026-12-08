#!/usr/bin/env python3
"""Renders the live view's recorded frames into the README's animation.

    XDIS_DEMO_DIR=target/demo cargo test -p xdis --lib record_demo_frames -- --ignored
    scripts/demo.py target/demo assets/demo.gif

Each frame file holds rows of cells (symbol, RRGGBB foreground, B when bold), as the test writes
them. Lines and blocks are drawn as shapes so that bars and borders join up; text uses DejaVu Sans
Mono. The frames go into a window with a title bar, and ffmpeg makes the GIF with one palette.
"""

import glob
import os
import shutil
import subprocess
import sys
import tempfile

from PIL import Image, ImageDraw, ImageFont

FONT = "/usr/share/fonts/TTF/DejaVuSansMono.ttf"
FONT_BOLD = "/usr/share/fonts/TTF/DejaVuSansMono-Bold.ttf"
SIZE = 13
CELL_W, CELL_H = 8, 17
PAD = 14
BAR = 34
BG = (0, 0, 0)
FPS = 4


def parse(path):
    rows = []
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            cells = []
            for i in range(0, len(parts) - 2, 3):
                sym, fg, bold = parts[i], parts[i + 1], parts[i + 2]
                cells.append((sym, tuple(int(fg[j:j + 2], 16) for j in (0, 2, 4)), bold == "B"))
            rows.append(cells)
    return rows


def shape(d, sym, x, y, fg):
    """Draws box-drawing and block characters as shapes; False when the font should."""
    w, h = CELL_W, CELL_H
    cx, cy = x + w // 2, y + h // 2
    if sym in "─━╸╺":
        t = 1 if sym == "─" else 3
        x0 = x if sym in "─━╸" else cx
        x1 = x + w if sym in "─━╺" else cx
        d.rectangle([x0, cy - t // 2, x1 - 1, cy - t // 2 + t - 1], fill=fg)
        return True
    if sym == "│":
        d.rectangle([cx, y, cx, y + h - 1], fill=fg)
        return True
    if sym in "╭╮╰╯":
        r = 3
        # The arc joins the cell's centre lines: right or left, and down or up.
        right = sym in "╭╰"
        down = sym in "╭╮"
        ox = cx + r if right else cx - r
        oy = cy + r if down else cy - r
        start = {"╭": 180, "╮": 270, "╯": 0, "╰": 90}[sym]
        d.arc([ox - r, oy - r, ox + r, oy + r], start, start + 90, fill=fg, width=1)
        if right:
            d.line([ox, cy, x + w - 1, cy], fill=fg)
        else:
            d.line([x, cy, ox, cy], fill=fg)
        if down:
            d.line([cx, oy, cx, y + h - 1], fill=fg)
        else:
            d.line([cx, y, cx, oy], fill=fg)
        return True
    if "⠀" <= sym <= "⣿":
        # Braille: bits 0-2 and 6 are the left column, top to bottom; 3-5 and 7 the right.
        bits = ord(sym) - 0x2800
        spots = [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (0, 3), (1, 3)]
        for bit, (col, row) in enumerate(spots):
            if bits >> bit & 1:
                dx = x + 1 + col * 4
                dy = y + 2 + row * 4
                d.rectangle([dx, dy, dx + 1, dy + 1], fill=fg)
        return True
    blocks = "▁▂▃▄▅▆▇█"
    if sym in blocks:
        n = blocks.index(sym) + 1
        top = y + h - round(h * n / 8)
        d.rectangle([x, top, x + w - 1, y + h - 1], fill=fg)
        return True
    if sym == "■":
        d.rectangle([x + 1, cy - 3, x + w - 2, cy + 3], fill=fg)
        return True
    return False


def render(rows, font, bold_font, title):
    cols, lines = len(rows[0]), len(rows)
    width = cols * CELL_W + 2 * PAD
    height = lines * CELL_H + 2 * PAD + BAR
    img = Image.new("RGB", (width, height), BG)
    d = ImageDraw.Draw(img)
    # Window chrome: a dark title bar with three dots and a title.
    d.rectangle([0, 0, width, BAR - 1], fill=(22, 22, 26))
    for i, c in enumerate([(220, 20, 60), (104, 24, 42), (58, 6, 20)]):
        d.ellipse([PAD + i * 20, BAR // 2 - 6, PAD + i * 20 + 12, BAR // 2 + 6], fill=c)
    tw = d.textlength(title, font=font)
    d.text(((width - tw) / 2, BAR // 2 - 8), title, font=font, fill=(150, 142, 152))
    for r, row in enumerate(rows):
        y = BAR + PAD + r * CELL_H
        for c, (sym, fg, bold) in enumerate(row):
            if not sym or sym == " ":
                continue
            x = PAD + c * CELL_W
            if shape(d, sym, x, y, fg):
                continue
            d.text((x, y + 1), sym, font=bold_font if bold else font, fill=fg)
    return img


def main():
    src, dst = sys.argv[1], sys.argv[2]
    font = ImageFont.truetype(FONT, SIZE)
    bold_font = ImageFont.truetype(FONT_BOLD, SIZE)
    files = sorted(glob.glob(os.path.join(src, "*.cells")))
    tmp = tempfile.mkdtemp(dir=os.environ.get("TMPDIR"))
    try:
        for i, path in enumerate(files):
            render(parse(path), font, bold_font, "xdis run comics-avif --in-place ~/comics").save(
                os.path.join(tmp, f"{i:03}.png")
            )
        palette = os.path.join(tmp, "palette.png")
        frames = os.path.join(tmp, "%03d.png")
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-framerate", str(FPS), "-i", frames,
             "-vf", "palettegen=max_colors=128:stats_mode=full", palette],
            check=True,
        )
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-framerate", str(FPS), "-i", frames, "-i", palette,
             "-lavfi", "paletteuse=dither=none:diff_mode=rectangle", "-loop", "0", dst],
            check=True,
        )
        poster = os.path.splitext(dst)[0] + ".png"
        shutil.copy(os.path.join(tmp, f"{len(files) // 2:03}.png"), poster)
    finally:
        shutil.rmtree(tmp)


if __name__ == "__main__":
    main()
