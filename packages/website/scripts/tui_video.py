#!/usr/bin/env python3
"""Rasterize an `ab ui --record` asciicast into the landing page's TUI video and poster.

    python3 scripts/tui_video.py CAST OUT_BASENAME [--scale 2] [--fps 30] [--poster-at S]

Writes OUT_BASENAME.mp4 (H.264, no audio) and OUT_BASENAME.png (the poster frame, also
the reduced-motion still). Cells are 8x16 CSS px with 20 CSS px of padding, drawn at
`--scale` device px per CSS px in JetBrains Mono, with the screenshot palette and
box-drawing and block characters drawn as geometry so lines join across cells.

Needs Pillow, ffmpeg, and JetBrains Mono (set JETBRAINS_MONO_DIR to the folder holding
JetBrainsMono-Regular.ttf if it is not installed system-wide).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

CELL_W, CELL_H, PAD = 8, 16, 20  # CSS px

BG = (20, 23, 29)  # #14171d, the screenshot well
FG = (198, 207, 221)
# ANSI named colors as sampled from the published dashboard capture.
NAMED = {
    0: (20, 23, 29),  # black
    1: (212, 116, 120),  # red
    2: (116, 185, 134),  # green
    3: (216, 170, 91),  # yellow
    4: (126, 164, 232),  # blue
    5: (167, 142, 214),  # magenta
    6: (114, 184, 182),  # cyan
    7: (198, 207, 221),  # gray
    8: (110, 119, 139),  # dark gray
    9: (230, 140, 144),
    10: (140, 205, 156),
    11: (232, 192, 120),
    12: (150, 186, 244),
    13: (190, 168, 232),
    14: (140, 206, 204),
    15: (238, 242, 249),  # white
}

FONT_FILES = {
    (False, False): "JetBrainsMono-Regular.ttf",
    (True, False): "JetBrainsMono-Bold.ttf",
    (False, True): "JetBrainsMono-Italic.ttf",
    (True, True): "JetBrainsMono-BoldItalic.ttf",
}
FONT_DIRS = [
    os.environ.get("JETBRAINS_MONO_DIR", ""),
    "/usr/share/fonts/truetype/jetbrains-mono",
    str(Path.home() / "Library/Fonts"),
    "/Library/Fonts",
    str(Path.home() / ".local/share/fonts"),
]

BOLD, DIM, ITALIC, UNDERLINE, REVERSE, STRIKE = 1, 2, 4, 8, 16, 32


def find_font(name: str) -> str:
    for d in FONT_DIRS:
        if d and (Path(d) / name).is_file():
            return str(Path(d) / name)
    sys.exit(f"JetBrains Mono not found ({name}); set JETBRAINS_MONO_DIR")


def xterm256(n: int) -> tuple[int, int, int]:
    if n < 16:
        return NAMED[n]
    if n < 232:
        n -= 16
        steps = [0, 95, 135, 175, 215, 255]
        return (steps[n // 36], steps[(n // 6) % 6], steps[n % 6])
    v = 8 + (n - 232) * 10
    return (v, v, v)


# --- Screen model -----------------------------------------------------------------------

class Screen:
    """The few escape sequences `ab ui --record` emits: CUP, ED 2, SGR and cursor show/hide."""

    CSI = re.compile(r"\x1b\[([?0-9;]*)([A-Za-z])")

    def __init__(self, cols: int, rows: int):
        self.cols, self.rows = cols, rows
        blank = (" ", None, None, 0)
        self.cells = [[blank] * cols for _ in range(rows)]
        self.x = self.y = 0
        self.cursor_visible = False
        self.style = (None, None, 0)

    def feed(self, data: str) -> None:
        pos = 0
        for m in self.CSI.finditer(data):
            self._text(data[pos : m.start()])
            self._csi(m.group(1), m.group(2))
            pos = m.end()
        self._text(data[pos:])

    def _text(self, text: str) -> None:
        fg, bg, attrs = self.style
        for ch in text:
            if 0 <= self.y < self.rows and 0 <= self.x < self.cols:
                self.cells[self.y][self.x] = (ch, fg, bg, attrs)
            self.x += 1

    def _csi(self, params: str, final: str) -> None:
        if final == "H":
            parts = [int(p) if p else 1 for p in params.split(";")] if params else [1, 1]
            self.y, self.x = parts[0] - 1, (parts[1] if len(parts) > 1 else 1) - 1
        elif final == "J" and params == "2":
            self.cells = [[(" ", None, None, 0)] * self.cols for _ in range(self.rows)]
        elif final in "hl" and params == "?25":
            self.cursor_visible = final == "h"
        elif final == "m":
            self._sgr([int(p) if p else 0 for p in params.split(";")] if params else [0])

    def _sgr(self, codes: list[int]) -> None:
        fg, bg, attrs = self.style
        i = 0
        flag = {1: BOLD, 2: DIM, 3: ITALIC, 4: UNDERLINE, 7: REVERSE, 9: STRIKE}
        while i < len(codes):
            c = codes[i]
            if c == 0:
                fg, bg, attrs = None, None, 0
            elif c in flag:
                attrs |= flag[c]
            elif 30 <= c <= 37:
                fg = NAMED[c - 30]
            elif 90 <= c <= 97:
                fg = NAMED[c - 90 + 8]
            elif 40 <= c <= 47:
                bg = NAMED[c - 40]
            elif 100 <= c <= 107:
                bg = NAMED[c - 100 + 8]
            elif c in (38, 48) and i + 1 < len(codes):
                if codes[i + 1] == 2 and i + 4 < len(codes):
                    color = tuple(codes[i + 2 : i + 5])
                    i += 4
                elif codes[i + 1] == 5 and i + 2 < len(codes):
                    color = xterm256(codes[i + 2])
                    i += 2
                else:
                    color = None
                if c == 38:
                    fg = color
                else:
                    bg = color
            elif c == 39:
                fg = None
            elif c == 49:
                bg = None
            i += 1
        self.style = (fg, bg, attrs)


# --- Glyphs -----------------------------------------------------------------------------

# Box drawing: (up, right, down, left) weights; 1 light, 2 heavy, 3 double.
BOX = {}


def _box(chars: str, spec: tuple[int, int, int, int]) -> None:
    for ch in chars:
        BOX[ch] = spec


_box("─", (0, 1, 0, 1)); _box("━", (0, 2, 0, 2)); _box("│", (1, 0, 1, 0)); _box("┃", (2, 0, 2, 0))
_box("┌╭", (0, 1, 1, 0)); _box("┐╮", (0, 0, 1, 1)); _box("└╰", (1, 1, 0, 0)); _box("┘╯", (1, 0, 0, 1))
_box("├", (1, 1, 1, 0)); _box("┤", (1, 0, 1, 1)); _box("┬", (0, 1, 1, 1)); _box("┴", (1, 1, 0, 1))
_box("┼", (1, 1, 1, 1)); _box("┏", (0, 2, 2, 0)); _box("┓", (0, 0, 2, 2)); _box("┗", (2, 2, 0, 0))
_box("┛", (2, 0, 0, 2)); _box("┣", (2, 2, 2, 0)); _box("┫", (2, 0, 2, 2)); _box("┳", (0, 2, 2, 2))
_box("┻", (2, 2, 0, 2)); _box("╋", (2, 2, 2, 2)); _box("═", (0, 3, 0, 3)); _box("║", (3, 0, 3, 0))
_box("╔", (0, 3, 3, 0)); _box("╗", (0, 0, 3, 3)); _box("╚", (3, 3, 0, 0)); _box("╝", (3, 0, 0, 3))
_box("╴", (0, 0, 0, 1)); _box("╶", (0, 1, 0, 0)); _box("╵", (1, 0, 0, 0)); _box("╷", (0, 0, 1, 0))

# Block elements as fractions of the cell: (x0, y0, x1, y1).
BLOCKS = {
    "█": (0, 0, 1, 1), "▀": (0, 0, 1, 0.5), "▄": (0, 0.5, 1, 1), "▌": (0, 0, 0.5, 1),
    "▐": (0.5, 0, 1, 1), "▁": (0, 7 / 8, 1, 1), "▂": (0, 6 / 8, 1, 1), "▃": (0, 5 / 8, 1, 1),
    "▅": (0, 3 / 8, 1, 1), "▆": (0, 2 / 8, 1, 1), "▇": (0, 1 / 8, 1, 1), "▏": (0, 0, 1 / 8, 1),
    "▎": (0, 0, 2 / 8, 1), "▍": (0, 0, 3 / 8, 1), "▋": (0, 0, 5 / 8, 1), "▊": (0, 0, 6 / 8, 1),
    "▉": (0, 0, 7 / 8, 1), "▔": (0, 0, 1, 1 / 8), "▕": (7 / 8, 0, 1, 1),
}
SHADES = {"░": 0.25, "▒": 0.5, "▓": 0.75}


def mix(a, b, t):
    return tuple(round(a[i] * (1 - t) + b[i] * t) for i in range(3))


class Glyphs:
    def __init__(self, scale: float):
        self.w = round(CELL_W * scale)
        self.h = round(CELL_H * scale)
        self.line = max(1, round(scale))
        size = CELL_W * scale / 0.6  # JetBrains Mono advance is 0.6 em
        self.fonts = {k: ImageFont.truetype(find_font(v), size=size) for k, v in FONT_FILES.items()}
        asc, desc = self.fonts[(False, False)].getmetrics()
        self.baseline = round((self.h - (asc + desc)) / 2 + asc)
        self.cache: dict = {}

    def cell(self, ch, fg, bg, attrs, cursor=False):
        key = (ch, fg, bg, attrs, cursor)
        img = self.cache.get(key)
        if img is None:
            img = self._draw(ch, fg, bg, attrs, cursor)
            self.cache[key] = img
        return img

    def _draw(self, ch, fg, bg, attrs, cursor):
        fg = fg or FG
        bg = bg or BG
        if attrs & REVERSE:
            fg, bg = bg, fg
        if cursor:
            fg, bg = BG, FG
        if attrs & DIM:
            fg = mix(fg, bg, 0.45)
        w, h, lw = self.w, self.h, self.line
        img = Image.new("RGB", (w, h), bg)
        d = ImageDraw.Draw(img)
        if ch in BOX:
            cx, cy = w // 2, h // 2
            for side, weight in enumerate(BOX[ch]):
                if not weight:
                    continue
                t = lw * (2 if weight == 2 else 1)
                offs = [0] if weight != 3 else [-lw, lw]
                for o in offs:
                    if side == 0:
                        d.rectangle([cx - t // 2 + o, 0, cx - t // 2 + o + t - 1, cy + t // 2], fill=fg)
                    elif side == 2:
                        d.rectangle([cx - t // 2 + o, cy - t // 2, cx - t // 2 + o + t - 1, h], fill=fg)
                    elif side == 1:
                        d.rectangle([cx - t // 2, cy - t // 2 + o, w, cy - t // 2 + o + t - 1], fill=fg)
                    else:
                        d.rectangle([0, cy - t // 2 + o, cx + t // 2, cy - t // 2 + o + t - 1], fill=fg)
        elif ch in BLOCKS:
            x0, y0, x1, y1 = BLOCKS[ch]
            d.rectangle([round(x0 * w), round(y0 * h), round(x1 * w) - 1, round(y1 * h) - 1], fill=fg)
        elif ch in SHADES:
            img.paste(mix(bg, fg, SHADES[ch]), (0, 0, w, h))
        elif ch != " ":
            font = self.fonts[(bool(attrs & BOLD), bool(attrs & ITALIC))]
            d.text((w / 2, self.baseline), ch, font=font, fill=fg, anchor="ms")
        if attrs & UNDERLINE:
            y = min(h - lw, self.baseline + round(lw * 2.5))
            d.rectangle([0, y, w, y + lw - 1], fill=fg)
        if attrs & STRIKE:
            d.rectangle([0, h // 2, w, h // 2 + lw - 1], fill=fg)
        return img


# --- Rendering ----------------------------------------------------------------------------

def render(cast: Path, out: Path, scale: float, fps: int, poster_at: float | None) -> None:
    lines = cast.read_text().splitlines()
    header = json.loads(lines[0])
    events = [json.loads(l) for l in lines[1:] if l.strip()]
    cols, rows = header["width"], header["height"]
    duration = events[-1][0] if events else 0

    g = Glyphs(scale)
    pad = round(PAD * scale)
    width = cols * g.w + 2 * pad
    height = rows * g.h + 2 * pad
    width += width % 2
    height += height % 2
    canvas = Image.new("RGB", (width, height), BG)
    screen = Screen(cols, rows)
    drawn: list[list] = [[None] * cols for _ in range(rows)]

    def paint():
        cur = (screen.y, screen.x) if screen.cursor_visible else None
        for y in range(rows):
            for x in range(cols):
                ch, fg, bg, attrs = screen.cells[y][x]
                key = (ch, fg, bg, attrs, cur == (y, x))
                if drawn[y][x] != key:
                    drawn[y][x] = key
                    canvas.paste(g.cell(*key), (pad + x * g.w, pad + y * g.h))

    ffmpeg = subprocess.Popen(
        [
            "ffmpeg", "-y", "-loglevel", "error",
            "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{width}x{height}", "-r", str(fps),
            "-i", "-",
            "-an", "-c:v", "libx264", "-preset", "veryslow", "-tune", "animation", "-crf", "20",
            "-pix_fmt", "yuv420p", "-movflags", "+faststart",
            str(out.with_suffix(".mp4")),
        ],
        stdin=subprocess.PIPE,
    )
    frames = max(1, round(duration * fps))
    poster_frame = frames - 1 if poster_at is None else min(frames - 1, round(poster_at * fps))
    ei = 0
    for k in range(frames):
        t = k / fps
        dirty = False
        while ei < len(events) and events[ei][0] <= t + 1e-9:
            if events[ei][1] == "o" and events[ei][2]:
                screen.feed(events[ei][2])
                dirty = True
            ei += 1
        if dirty:
            paint()
        assert ffmpeg.stdin is not None
        ffmpeg.stdin.write(canvas.tobytes())
        if k == poster_frame:
            canvas.save(out.with_suffix(".png"), optimize=True)
    assert ffmpeg.stdin is not None
    ffmpeg.stdin.close()
    if ffmpeg.wait() != 0:
        sys.exit("ffmpeg failed")
    print(f"{out.with_suffix('.mp4')}: {width}x{height}, {frames} frames")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("cast", type=Path)
    ap.add_argument("out", type=Path, help="output path without extension")
    ap.add_argument("--scale", type=float, default=2.0)
    ap.add_argument("--fps", type=int, default=30)
    ap.add_argument("--poster-at", type=float, default=None, help="poster time in seconds (default: last frame)")
    a = ap.parse_args()
    render(a.cast, a.out, a.scale, a.fps, a.poster_at)


if __name__ == "__main__":
    main()
