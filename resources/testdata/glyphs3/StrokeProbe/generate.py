# /// script
# requires-python = ">=3.10"
# dependencies = ["openstep-plist>=0.3"]
# ///
"""Generate StrokeProbe.glyphs — a probe font for Glyphs path strokes.

Each glyph isolates one variable of how Glyphs expands a stroked path (the
`attr` dict on a Glyphs 3 path: `strokeWidth`, `strokeHeight`,
`lineCapStart`/`lineCapEnd`, `strokePos`, `fill`) into outlines. Export it with
Glyphs (see README.md) and dump the result with `../SkinProbe/dump_otf.py` to
get the oracle `tests/strokes.rs` holds the engine to.

Run with:  uv run generate.py
"""

from pathlib import Path

import openstep_plist

OUT = Path(__file__).parent / "StrokeProbe.glyphs"


def attr(w=None, h=None, start=None, end=None, pos=None, fill=None):
    a = {}
    for key, value in (
        ("strokeWidth", w),
        ("strokeHeight", h),
        ("lineCapStart", start),
        ("lineCapEnd", end),
        ("strokePos", pos),
        ("fill", fill),
    ):
        if value is not None:
            a[key] = value
    return a


H = [(100, 500, "l"), (900, 500, "l")]
V = [(500, 100, "l"), (500, 900, "l")]
D = [(100, 100, "l"), (900, 900, "l")]
D30 = [(100, 300, "l"), (793, 700, "l")]
ARC = [(100, 500, "l"), (100, 721, "o"), (279, 900, "o"), (500, 900, "c")]
S = [(100, 100, "l"), (100, 600, "o"), (900, 400, "o"), (900, 900, "c")]
SQ = [(200, 200, "l"), (800, 200, "l"), (800, 800, "l"), (200, 800, "l")]
CORNER = [(100, 100, "l"), (500, 900, "l"), (900, 100, "l")]
SHARP = [(100, 100, "l"), (500, 900, "l"), (560, 100, "l")]
CURVECORNER = [
    (100, 100, "l"),
    (100, 600, "o"),
    (300, 900, "o"),
    (600, 900, "c"),
    (900, 300, "l"),
]
# A closed circle, drawn counter-clockwise (Glyphs puts the start node last).
CIRCLE = [
    (900, 721, "o"), (721, 900, "o"), (500, 900, "cs"),
    (279, 900, "o"), (100, 721, "o"), (100, 500, "cs"),
    (100, 279, "o"), (279, 100, "o"), (500, 100, "cs"),
    (721, 100, "o"), (900, 279, "o"), (900, 500, "cs"),
]  # fmt: skip
# A closed path crossing itself: the top lobe turns counter-clockwise, the
# bottom one clockwise. Glyphs keeps both counters open.
FIGURE8 = [
    (700, 600, "o"), (800, 700, "o"), (800, 800, "cs"),
    (800, 950, "o"), (200, 950, "o"), (200, 800, "cs"),
    (200, 700, "o"), (300, 600, "o"), (500, 500, "cs"),
    (700, 400, "o"), (800, 300, "o"), (800, 200, "cs"),
    (800, 50, "o"), (200, 50, "o"), (200, 200, "cs"),
    (200, 300, "o"), (300, 400, "o"), (500, 500, "cs"),
]  # fmt: skip

PROBES = {
    # thickness: strokeWidth is the horizontal thickness, strokeHeight the vertical
    "hbar": [(H, 0, attr(100, 300, 0, 0))],
    "vbar": [(V, 0, attr(100, 300, 0, 0))],
    "diag": [(D, 0, attr(100, 300, 0, 0))],
    "hbarnoh": [(H, 0, attr(100, None, 0, 0))],
    "vbarnoh": [(V, 0, attr(100, None, 0, 0))],
    # caps
    "capnone": [(V, 0, attr(200))],
    **{f"cap{k}": [(V, 0, attr(200, None, k, k))] for k in range(5)},
    "capmix": [(V, 0, attr(200, None, 1, 2))],
    "hcap1wh": [(H, 0, attr(100, 300, 1, 1))],
    "vcap1wh": [(V, 0, attr(100, 300, 1, 1))],
    "dcap1wh": [(D, 0, attr(100, 300, 1, 1))],
    "dcap1": [(D, 0, attr(200, None, 1, 1))],
    "dcap2": [(D, 0, attr(200, None, 2, 2))],
    "dcap3": [(D, 0, attr(200, None, 3, 3))],
    "dcap4": [(D, 0, attr(200, None, 4, 4))],
    "hcap3wh": [(H, 0, attr(100, 300, 3, 3))],
    "hcap4": [(H, 0, attr(100, None, 4, 4))],
    "d30cap4": [(D30, 0, attr(100, None, 4, 4))],
    "vcap2w100": [(V, 0, attr(100, None, 2, 2))],
    "vcap2w400": [(V, 0, attr(400, None, 2, 2))],
    # curves
    "arc": [(ARC, 0, attr(100, None, 0, 0))],
    "arcwh": [(ARC, 0, attr(100, 300, 0, 0))],
    "scurve": [(S, 0, attr(100, None, 0, 0))],
    "scurvewh": [(S, 0, attr(152, 144, 1, 1))],
    # joins
    "corner": [(CORNER, 0, attr(100, None, 0, 0))],
    "sharp": [(SHARP, 0, attr(100, None, 0, 0))],
    "curvecorner": [(CURVECORNER, 0, attr(100, None, 1, 1))],
    # closed paths
    "sq": [(SQ, 1, attr(100))],
    "sqpos1": [(SQ, 1, attr(100, pos=1))],
    "sqposm1": [(SQ, 1, attr(100, pos=-1))],
    "sqcwpos1": [(SQ[::-1], 1, attr(100, pos=1))],
    "sqfill": [(SQ, 1, attr(100, fill=1))],
    "sqwh": [(SQ, 1, attr(100, 300))],
    "circle": [(CIRCLE, 1, attr(152, 144))],
    "circlepos1": [(CIRCLE, 1, attr(152, 144, pos=1))],
    "circlefill": [(CIRCLE, 1, attr(152, 144, fill=1))],
    "figure8": [(FIGURE8, 1, attr(100))],
    # unstroked, for contrast
    "sqplain": [(SQ, 1, {})],
    "openplain": [(V, 0, {})],
    # two strokes in one layer
    "cross": [(V, 0, attr(100, None, 1, 1)), (H, 0, attr(100, None, 1, 1))],
}


def glyph(name, shapes):
    return {
        "glyphname": name,
        "layers": [
            {
                "layerId": "m01",
                "shapes": [
                    {
                        **({"attr": a} if a else {}),
                        "closed": closed,
                        "nodes": [list(n) for n in nodes],
                    }
                    for nodes, closed, a in shapes
                ],
                "width": 1000,
            }
        ],
    }


font = {
    ".appVersion": "3260",
    ".formatVersion": 3,
    "familyName": "StrokeProbe",
    "fontMaster": [
        {
            "id": "m01",
            "metricValues": [{"pos": 800}, {"pos": 700}, {}, {"pos": -200}],
            "name": "Regular",
        }
    ],
    "glyphs": [glyph(n, s) for n, s in PROBES.items()],
    "instances": [{"name": "Regular"}],
    "metrics": [
        {"type": "ascender"},
        {"type": "cap height"},
        {"type": "baseline"},
        {"type": "descender"},
    ],
    "unitsPerEm": 1000,
    "versionMajor": 1,
    "versionMinor": 0,
}

OUT.write_text(openstep_plist.dumps(font, indent=0) + "\n")
print(f"wrote {OUT} ({len(PROBES)} probes)")
