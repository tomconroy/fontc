"""Write FillProbe.glyphs: filled path strokes on a circle, each way round.

Six glyphs, A to F, each a circle of radius 300 about (500, 500) stroked
100 units wide with `fill` set: counter-clockwise (A to C) or clockwise
(D to F), with `strokePos` 0, 1 and -1. Nothing here derives from any font.

Run with:  python3 generate.py
"""

from pathlib import Path

OUT = Path(__file__).parent / "FillProbe.glyphs"

K = 300 * 0.5523
CCW = [
    (800, 500 + K, "o"), (500 + K, 800, "o"), (500, 800, "c"),
    (500 - K, 800, "o"), (200, 500 + K, "o"), (200, 500, "c"),
    (200, 500 - K, "o"), (500 - K, 200, "o"), (500, 200, "c"),
    (500 + K, 200, "o"), (800, 500 - K, "o"), (800, 500, "c"),
]  # fmt: skip
# the same circle the other way round, start node still last
CW = list(reversed(CCW))
CW = CW[1:] + CW[:1]


def path(nodes, pos):
    pts = ",\n".join(f"({round(x)},{round(y)},{t})" for x, y, t in nodes)
    p = f"strokePos = {pos};\n" if pos else ""
    return f"{{\nattr = {{\nfill = 1;\n{p}strokeWidth = 100;\n}};\nclosed = 1;\nnodes = (\n{pts}\n);\n}}"


glyphs = []
unicode = 65
for direction, nodes in (("ccw", CCW), ("cw", CW)):
    for pos, tag in ((0, "pos0"), (1, "pos1"), (-1, "posm1")):
        glyphs.append(
            f"{{\nglyphname = {direction}{tag};\nlayers = (\n{{\nlayerId = m01;\nshapes = (\n"
            f"{path(nodes, pos)}\n);\nwidth = 1000;\n}}\n);\nunicode = {unicode};\n}}"
        )
        unicode += 1

OUT.write_text(
    '{\n.appVersion = "3260";\n.formatVersion = 3;\nfamilyName = FillProbe;\n'
    "fontMaster = (\n{\nid = m01;\nname = Regular;\n}\n);\nglyphs = (\n"
    + ",\n".join(glyphs)
    + "\n);\nunitsPerEm = 1000;\nversionMajor = 1;\nversionMinor = 0;\n}\n"
)
