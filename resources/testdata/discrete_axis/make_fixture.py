"""Generate fontc's discrete-axis test fixture: four UFOs and three designspaces."""
import re, sys, pathlib, shutil
import ufoLib2
from ufoLib2.objects import Glyph

out = pathlib.Path(sys.argv[1]); out.mkdir(parents=True, exist_ok=True)

def box(pen, x0, y0, x1, y1, skew):
    s = lambda x, y: (round(x + y * skew), y)
    pen.moveTo(s(x0, y0)); pen.lineTo(s(x1, y0)); pen.lineTo(s(x1, y1)); pen.lineTo(s(x0, y1)); pen.closePath()

def make(style, weight, italic):
    f = ufoLib2.Font()
    i = f.info
    i.familyName = "Discrete Axis"; i.styleName = style
    i.styleMapFamilyName = "Discrete Axis"
    i.styleMapStyleName = {"Regular": "regular", "Bold": "bold", "Italic": "italic", "Bold Italic": "bold italic"}[style]
    i.unitsPerEm = 1000; i.ascender = 750; i.descender = -250; i.xHeight = 500; i.capHeight = 700
    i.italicAngle = -12 if italic else 0
    i.openTypeOS2WeightClass = weight
    i.versionMajor = 1; i.versionMinor = 0
    skew = 0.2126 if italic else 0.0  # tan(12 degrees)
    stem = 80 if weight == 400 else 160
    for name, uni, width, draw in [
        ("space", 0x20, 250, None),
        ("I", 0x49, 200 + stem, lambda p: box(p, 100, 0, 100 + stem, 700, skew)),
        ("l", 0x6C, 200 + stem, lambda p: box(p, 100, 0, 100 + stem, 750, skew)),
        ("hyphen", 0x2D, 400, lambda p: box(p, 60, 250, 340, 250 + stem // 2, skew)),
    ]:
        g = f.newGlyph(name); g.unicodes = [uni]; g.width = width
        if draw: draw(g.getPen())
    f.features.text = "languagesystem DFLT dflt;\nfeature kern {\n  pos I l -10;\n} kern;\n"
    f.lib["public.glyphOrder"] = ["space", "I", "l", "hyphen"]
    path = out / f"DiscreteAxis-{style.replace(' ', '')}.ufo"
    if path.exists(): shutil.rmtree(path)
    f.save(path)

for style, weight, italic in [("Regular", 400, False), ("Bold", 700, False), ("Italic", 400, True), ("Bold Italic", 700, True)]:
    make(style, weight, italic)

SOURCES = """  <sources>
    <source filename="DiscreteAxis-Regular.ufo" name="Discrete Axis Regular" familyname="Discrete Axis" stylename="Regular">
      <location><dimension name="Weight" xvalue="400"/><dimension name="Italic" xvalue="0"/></location>
    </source>
    <source filename="DiscreteAxis-Bold.ufo" name="Discrete Axis Bold" familyname="Discrete Axis" stylename="Bold">
      <location><dimension name="Weight" xvalue="700"/><dimension name="Italic" xvalue="0"/></location>
    </source>
    <source filename="DiscreteAxis-Italic.ufo" name="Discrete Axis Italic" familyname="Discrete Axis" stylename="Italic">
      <location><dimension name="Weight" xvalue="400"/><dimension name="Italic" xvalue="1"/></location>
    </source>
    <source filename="DiscreteAxis-BoldItalic.ufo" name="Discrete Axis Bold Italic" familyname="Discrete Axis" stylename="Bold Italic">
      <location><dimension name="Weight" xvalue="700"/><dimension name="Italic" xvalue="1"/></location>
    </source>
  </sources>
"""
def inst(style, wght, ital, smstyle, smfamily="Discrete Axis"):
    fn = style.replace(" ", "")
    return f"""    <instance name="Discrete Axis {style}" familyname="Discrete Axis" stylename="{style}" filename="instances/DiscreteAxis-{fn}.ufo" stylemapfamilyname="{smfamily}" stylemapstylename="{smstyle}">
      <location><dimension name="Weight" xvalue="{wght}"/><dimension name="Italic" xvalue="{ital}"/></location>
    </instance>
"""
INSTANCES = "  <instances>\n" + "".join([
    inst("Regular", 400, 0, "regular"),
    inst("Medium", 500, 0, "regular", "Discrete Axis Medium"),
    inst("Bold", 700, 0, "bold"),
    inst("Italic", 400, 1, "italic"),
    inst("Medium Italic", 500, 1, "italic", "Discrete Axis Medium"),
    inst("Bold Italic", 700, 1, "bold italic"),
]) + "  </instances>\n"
AXES = """  <axes>
    <axis tag="wght" name="Weight" minimum="400" maximum="700" default="400">
      <labels>
        <label uservalue="400" name="Regular" elidable="true" linkeduservalue="700"/>
        <label uservalue="500" name="Medium"/>
        <label uservalue="700" name="Bold"/>
      </labels>
    </axis>
    <axis tag="ital" name="Italic" values="0 1" default="0">
      <labels>
        <label uservalue="0" name="Upright" elidable="true" linkeduservalue="1"/>
        <label uservalue="1" name="Italic"/>
      </labels>
    </axis>
  </axes>
"""
VFS = """  <variable-fonts>
    <variable-font name="DiscreteAxisVF">
      <axis-subsets>
        <axis-subset name="Weight"/>
        <axis-subset name="Italic" uservalue="0"/>
      </axis-subsets>
    </variable-font>
    <variable-font name="DiscreteAxisVF-Italic">
      <axis-subsets>
        <axis-subset name="Weight"/>
        <axis-subset name="Italic" uservalue="1"/>
      </axis-subsets>
    </variable-font>
  </variable-fonts>
"""
HEAD = "<?xml version='1.0' encoding='UTF-8'?>\n<!-- A continuous weight axis and a discrete italic axis, like Baskervville's, made by make_fixture.py -->\n<designspace format=\"5.0\">\n"
(out / "DiscreteAxis.designspace").write_text(HEAD + AXES + SOURCES + VFS + INSTANCES + "</designspace>\n")
(out / "DiscreteAxisNoVF.designspace").write_text(HEAD + AXES + SOURCES + INSTANCES + "</designspace>\n")
# Instances that state only their family and style, the style-map names left
# to the axis labels as fontmake makes them, and an elided fallback name
LABEL_HEAD = HEAD.replace("made by make_fixture.py", "style-map names from the labels, made by make_fixture.py")
LABEL_AXES = AXES.replace("  <axes>", '  <axes elidedfallbackname="Regular">', 1)
LABEL_INSTANCES = re.sub(r' stylemap(family|style)name="[^"]*"', "", INSTANCES)
(out / "DiscreteAxisStatNames.designspace").write_text(LABEL_HEAD + LABEL_AXES + SOURCES + VFS + LABEL_INSTANCES + "</designspace>\n")
