"""Write StrokesTwoMasters.glyphs: a two-master source drawn with path strokes.

Each glyph strokes one path whose two masters (Light, wght 400; Bold, wght
700) expand to outlines with different numbers of nodes when each is fitted
alone: the build has to expand them compatibly to make a variable font. Nothing
here derives from any font.

Run with:  python3 generate.py
"""

from pathlib import Path

OUT = Path(__file__).parent / "StrokesTwoMasters.glyphs"

LIGHT, BOLD = "m01", "m02"


def attr(width, height=None, start=None, end=None, pos=None, fill=None):
    items = [("strokeWidth", width), ("strokeHeight", height)]
    items += [("lineCapStart", start), ("lineCapEnd", end)]
    items += [("strokePos", pos), ("fill", fill)]
    return "".join(f"{k} = {v};\n" for k, v in sorted(items) if v is not None)


def path(nodes, stroke, closed=False):
    pts = ",\n".join(f"({x},{y},{t})" for x, y, t in nodes)
    return f"{{\nattr = {{\n{stroke}}};\nclosed = {int(closed)};\nnodes = (\n{pts}\n);\n}}"


def layer(layer_id, shapes, width=1000, extra=""):
    body = ",\n".join(shapes)
    shapes = f"shapes = (\n{body}\n);\n" if shapes else ""
    return f"{{\n{extra}layerId = {layer_id};\n{shapes}width = {width};\n}}"


def glyph(name, layers, unicode=None):
    uni = f"unicode = {unicode};\n" if unicode else ""
    return f"{{\nglyphname = {name};\nlayers = (\n" + ",\n".join(layers) + f"\n);\n{uni}}}"


def scaled(nodes, sx, sy):
    return [(round(x * sx), round(y * sy), t) for x, y, t in nodes]


# An S: a stroke much taller than wide curves its offsets hard.
S = [
    (100, 100, "l"),
    (400, 0, "o"),
    (500, 300, "o"),
    (300, 400, "c"),
    (100, 500, "o"),
    (200, 800, "o"),
    (500, 700, "c"),
]
# A hook that turns back on itself: the Bold stroke folds a loop into it.
HOOK = [
    (600, 680, "l"),
    (550, 640, "o"),
    (490, 620, "o"),
    (430, 620, "c"),
    (360, 620, "o"),
    (300, 640, "o"),
    (258, 680, "c"),
    (250, 688, "o"),
    (248, 686, "o"),
    (255, 677, "c"),
    (320, 590, "o"),
    (350, 480, "o"),
    (350, 360, "c"),
]
# A corner rounded tighter than the Bold stroke: its inside is cut there,
# mitred in Light.
BRACKET = [
    (700, 0, "l"),
    (250, 0, "l"),
    (234, 0, "o"),
    (226, 8, "o"),
    (226, 24, "c"),
    (226, 700, "l"),
]
# A short first segment that the Bold round inset cap trims away whole.
INSET = [
    (100, 100, "l"),
    (130, 100, "l"),
    (130, 300, "o"),
    (330, 500, "o"),
    (600, 500, "c"),
]
# A closed circle, start node last.
RING = [
    (500, 650, "o"),
    (650, 500, "o"),
    (650, 350, "c"),
    (650, 200, "o"),
    (500, 50, "o"),
    (350, 50, "c"),
    (200, 50, "o"),
    (50, 200, "o"),
    (50, 350, "c"),
    (50, 500, "o"),
    (200, 650, "o"),
    (350, 650, "c"),
]
# An open bowl, stroked on its left only.
BOWL = [
    (100, 600, "l"),
    (100, 200, "o"),
    (300, 50, "o"),
    (500, 50, "c"),
    (700, 50, "o"),
    (800, 250, "o"),
    (800, 600, "c"),
]


def stroked(name, unicode, light, bold, closed=False, light_nodes=None, bold_nodes=None):
    return glyph(
        name,
        [
            layer(LIGHT, [path(light_nodes or NODES[name], light, closed)]),
            layer(BOLD, [path(bold_nodes or NODES[name], bold, closed)]),
        ],
        unicode,
    )


NODES = {"scurve": S, "hook": HOOK, "bracket": BRACKET, "inset": INSET, "ring": RING, "bowl": BOWL}

glyphs = [
    glyph("space", [layer(LIGHT, [], 250), layer(BOLD, [], 250)], 32),
    stroked("scurve", 83, attr(20, 60, 1, 1), attr(60, 300, 1, 1)),
    stroked("hook", 104, attr(20, 20, 1, 1), attr(144, 144, 1, 1)),
    stroked("bracket", 91, attr(10, 10, 0, 3), attr(144, 144, 0, 3)),
    stroked("inset", 105, attr(20, 20, 2, 2), attr(144, 144, 2, 2)),
    stroked("ring", 111, attr(30), attr(120, 160), closed=True),
    stroked(
        "bowl",
        117,
        attr(40, 40, 3, 4, pos=1),
        attr(160, 120, 3, 4, pos=1),
        bold_nodes=scaled(BOWL, 1.1, 1.0),
    ),
]

FONT = """{
.appVersion = "3260";
.formatVersion = 3;
axes = (
{
name = Weight;
tag = wght;
}
);
familyName = "Strokes Two Masters";
fontMaster = (
{
axesValues = (
400
);
id = m01;
metricValues = (
{
pos = 800;
},
{
pos = 700;
},
{
pos = -200;
}
);
name = Light;
},
{
axesValues = (
700
);
id = m02;
metricValues = (
{
pos = 800;
},
{
pos = 700;
},
{
pos = -200;
}
);
name = Bold;
}
);
glyphs = (
%s
);
instances = (
{
axesValues = (
400
);
instanceInterpolations = {
m01 = 1;
};
name = Light;
weightClass = 300;
},
{
axesValues = (
550
);
instanceInterpolations = {
m01 = 0.5;
m02 = 0.5;
};
name = Medium;
weightClass = 500;
},
{
axesValues = (
700
);
instanceInterpolations = {
m02 = 1;
};
name = Bold;
weightClass = 700;
},
{
name = Variable;
type = variable;
}
);
metrics = (
{
type = ascender;
},
{
type = "cap height";
},
{
type = descender;
}
);
unitsPerEm = 1000;
versionMajor = 1;
versionMinor = 0;
}
"""

OUT.write_text(FONT % ",\n".join(glyphs))
