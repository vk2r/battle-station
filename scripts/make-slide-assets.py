#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["fonttools==4.67.0"]
# ///
"""Write the drawn pieces of assets/presentation.pptx as SVG, with the text as
outlines, and a PNG of each beside it (through rsvg-convert), at the size the
slide shows them (slide px, 2400x1350).

  assets/battlestation-icon.svg/png       the panel's reticle, in yellow
  assets/battlestation-title.svg/png      "BattleStation", JetBrains Mono Bold 85 px
  assets/battlestation-subtitle.svg/png   the two-line tagline, yellow, 50 px
  assets/features/feature-*.svg/png       the feature list: a yellow diamond,
                                          the name (Bold 40 px, white) and one
                                          grey line under it (27 px)
  assets/features/compatible-with.svg/png the two labels of the footer row,
  assets/features/works-with.svg/png      grey, 28 px
  assets/pills/pill-*.svg/png             one pill per runtime: yellow outline,
                                          name in Bold 28 px, white
  assets/features/brand-*.svg/png         a GPU brand: its colour swatch and name
  assets/preview/bar-*.svg/png            the bar strip above each capture

The captures themselves (assets/preview/panel-*.png) are screenshots of the
panel, not drawn here. Change the words or colours below, run this, then
replace the pictures in the presentation and run scripts/make-preview.py
(which reads only the presentation).

Needs JetBrains Mono installed (fc-match finds it) and rsvg-convert.

Usage: uv run --script scripts/make-slide-assets.py
"""
import math
import subprocess
from pathlib import Path

from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"

TITLE = "BattleStation"
TAGLINE = ["Your hardware at a glance.", "Right in the Omarchy bar."]
# (slug, name, line)
FEATURES = [
    ("live-hardware", "Live hardware", "GPU, CPU and RAM right in the bar"),
    ("local-llms", "Local LLMs", "Runtimes, VRAM and context, with Detach"),
    ("floating-widget", "Floating widget", "Pop the panel out and keep it on screen"),
    ("batteryproxy", "BatteryProxy", "Saves energy by optimizing runtime usage"),
    ("multilingual", "Multilingual", "8 languages available"),
]
LABELS = [("compatible-with", "Compatible with:"), ("works-with", "Works with:")]
# (slug, name): the runtimes the engine reads (README, app/src)
RUNTIMES = [("llamacpp", "Llama.cpp"), ("ollama", "Ollama"), ("lmstudio", "LM Studio"), ("vllm", "vLLM"), ("unsloth", "Unsloth")]
BRANDS = [("nvidia", "NVIDIA", "#76b900"), ("amd", "AMD", "#ed1c24"), ("intel", "Intel", "#0071c5")]

WHITE, TEXT, YELLOW, LABEL = "#f4edf4", "#efe6ef", "#d4a600", "#bfb4c2"
BAR, DOT, PILL, WIDGET, TRACK, LEVEL, GREEN = (
    "#0d0612", "#332d37", "#29232e", "#1d1722", "#6e6a6e", "#c3c8c3", "#5fa300")


def font_file(pattern):
    return subprocess.run(["fc-match", "-f", "%{file}", pattern],
                          check=True, capture_output=True, text=True).stdout


class Face:
    def __init__(self, pattern):
        self.font = TTFont(font_file(pattern))
        self.cmap, self.glyphs = self.font.getBestCmap(), self.font.getGlyphSet()
        self.upm = self.font["head"].unitsPerEm

    def advance(self, text, size, track=0):
        """Width in px: track is extra px between letters."""
        hmtx = self.font["hmtx"]
        return sum(hmtx[self.cmap[ord(c)]][0] for c in text) * size / self.upm + track * (len(text) - 1)

    def paths(self, text, x, baseline, size, fill, track=0):
        """One <path> per glyph, in px, from pen position x on baseline."""
        k = size / self.upm
        out = []
        for ch in text:
            name = self.cmap[ord(ch)]
            pen = SVGPathPen(self.glyphs)
            self.glyphs[name].draw(TransformPen(pen, (k, 0, 0, -k, x, baseline)))
            if pen.getCommands():
                out.append(f'<path fill="{fill}" d="{pen.getCommands()}"/>')
            x += self.font["hmtx"][name][0] * k + track
        return out


def write(path, w, h, body):
    w, h = round(w), round(h)
    svg = (f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}">\n  '
           + "\n  ".join(body) + "\n</svg>\n")
    path.write_text(svg)
    subprocess.run(["rsvg-convert", "-w", str(w), "-h", str(h), "-o", str(path.with_suffix(".png")), str(path)],
                   check=True)
    print(f"make-slide-assets: wrote {path.relative_to(ROOT)} ({w}x{h})")


REGULAR, BOLD = Face("JetBrains Mono:regular"), Face("JetBrains Mono:bold")


def icon():
    # The panel header's reticle (Panel.qml), on its 24-unit grid, 2.727 px
    # per unit so its corners span 60 px; all yellow, as in the old preview.
    body = [
        f'<g transform="translate(2.3 2.3) scale(2.7273)" fill="none" stroke="{YELLOW}" stroke-linecap="square">',
        '  <path stroke-width="2" d="M2 7 V2 H7 M17 2 H22 V7 M22 17 V22 H17 M7 22 H2 V17"/>',
        '  <path stroke-width="1.75" d="M16.17 7.68 A6 6 0 0 1 16.17 16.32 M13.65 17.77 A6 6 0 0 1 6.18 13.45 '
        'M6.18 10.55 A6 6 0 0 1 13.65 6.23"/>',
        f'  <path fill="{YELLOW}" stroke="none" d="M11 11 H13 V13 H11 Z"/>',
        "</g>",
    ]
    write(ASSETS / "battlestation-icon.svg", 70, 70, body)


def title():
    size = 85
    write(ASSETS / "battlestation-title.svg", BOLD.advance(TITLE, size) + 17, 120,
          BOLD.paths(TITLE, 8.5, 96.8, size, WHITE))


def subtitle():
    size, body = 50, []
    for i, line in enumerate(TAGLINE):
        body += REGULAR.paths(line, 10, 50 + 66 * i, size, YELLOW)
    w = max(REGULAR.advance(t, size) for t in TAGLINE) + 20
    write(ASSETS / "battlestation-subtitle.svg", w, 135, body)


def features():
    # As in Mission's list: a 22 px diamond on the name's x-height, the name
    # and the line 40 px to its right, 44 px between the two baselines.
    name_size, line_size, text_x = 40, 27, 40
    for slug, name, line in FEATURES:
        body = [f'<path fill="{YELLOW}" d="M11 16 L22 27 L11 38 L0 27 Z"/>']
        body += BOLD.paths(name, text_x, 40, name_size, WHITE)
        body += REGULAR.paths(line, text_x, 84, line_size, LABEL)
        w = text_x + max(BOLD.advance(name, name_size), REGULAR.advance(line, line_size))
        write(ASSETS / "features" / f"feature-{slug}.svg", w + 4, 96, body)


def labels():
    size = 28
    for slug, text in LABELS:
        write(ASSETS / "features" / f"{slug}.svg", REGULAR.advance(text, size) + 2, 40,
              REGULAR.paths(text, 0, 29, size, LABEL))


def pills():
    # Mission's pill in BattleStation's colours: a round-ended 3 px yellow
    # outline on the bar's dark fill, 56 px tall, 24 px either side of the name.
    size, h, pad, stroke = 28, 56, 24, 3
    for slug, name in RUNTIMES:
        w = BOLD.advance(name, size) + 2 * pad
        r = (h - stroke) / 2
        body = [f'<rect x="{stroke / 2}" y="{stroke / 2}" width="{w - stroke}" height="{h - stroke}" rx="{r}" '
                f'fill="{BAR}" stroke="{YELLOW}" stroke-width="{stroke}"/>']
        body += BOLD.paths(name, pad, 38, size, WHITE)
        write(ASSETS / "pills" / f"pill-{slug}.svg", w, h, body)


def brands():
    # A 26 px swatch in the brand's colour, then its name; 56 px tall so it
    # centres on the pills' row.
    size = 28
    for slug, name, colour in BRANDS:
        body = [f'<rect x="0" y="15" width="26" height="26" fill="{colour}"/>']
        body += REGULAR.paths(name, 38, 38, size, TEXT)
        write(ASSETS / "features" / f"brand-{slug}.svg", 38 + REGULAR.advance(name, size) + 2, 56, body)


def widget(x, ring):
    """The bar widget as the old preview drew it: three meters and, with a
    model loaded, the VRAM ring, on a rounded tile with the open underline."""
    w = 112 if ring else 78
    out = [f'<rect x="{x}" y="4" width="{w}" height="43" rx="10" fill="{WIDGET}"/>']
    for i, (top, colour) in enumerate([(30, LEVEL), (27, LEVEL), (30, GREEN)]):
        bx = x + 14 + 19.5 * i
        out.append(f'<rect x="{bx}" y="11" width="11" height="30" rx="5.5" fill="{TRACK}"/>')
        out.append(f'<rect x="{bx}" y="{top}" width="11" height="{41 - top}" rx="5.5" fill="{colour}"/>')
    if ring:
        cx, cy, r = x + 87, 25.5, 10
        out.append(f'<circle cx="{cx}" cy="{cy}" r="{r}" fill="none" stroke="{TRACK}" stroke-width="5"/>')
        # 58 % of the ring, clockwise from 12 o'clock
        arc = 2 * math.pi * r
        out.append(f'<circle cx="{cx}" cy="{cy}" r="{r}" fill="none" stroke="{YELLOW}" stroke-width="5" '
                   f'stroke-dasharray="{arc * 0.58:.2f} {arc:.2f}" transform="rotate(-90 {cx} {cy})"/>')
    out.append(f'<rect x="{x + 10}" y="47" width="{w - 20}" height="3" fill="{YELLOW}"/>')
    return out


def bars():
    for slug, x, ring in [("with-runtimes", 244, True), ("without-runtimes", 261, False)]:
        body = [f'<rect width="580" height="53" fill="{BAR}"/>']
        body += [f'<circle cx="{cx}" cy="25.5" r="7" fill="{DOT}"/>' for cx in (30, 64, 98)]
        body += widget(x, ring)
        body += [f'<rect x="{px}" y="19" width="{pw}" height="14" rx="7" fill="{PILL}"/>'
                 for px, pw in ((390, 70), (480, 56))]
        write(ASSETS / "preview" / f"bar-{slug}.svg", 580, 53, body)


for folder in ("features", "pills", "preview"):
    (ASSETS / folder).mkdir(exist_ok=True)
icon()
title()
subtitle()
features()
labels()
pills()
brands()
bars()
