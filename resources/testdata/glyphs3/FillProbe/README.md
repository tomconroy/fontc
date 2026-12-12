# FillProbe

`generate.py` writes this synthetic Glyphs 3 source; nothing in it derives
from any font. Each of its glyphs is a circle stroked with `fill` set:

- A to C run counter-clockwise, D to F clockwise.
- Each set has `strokePos` 0, 1 and −1.

Glyphs 3.5 (3532) and 4.1.1 (4108) export these bounds, both versions the
same. For the export, an instance and metrics were added; the glyphs were
unchanged.

| glyph | bounds |
|---|---|
| A ccwpos0 | 150..850 |
| B ccwpos1 | 200..800 |
| C ccwposm1 | 100..900 |
| D cwpos0 | 250..750 |
| E cwpos1 | 200..800 |
| F cwposm1 | 300..700 |

So a filled stroke keeps its path's right side, whichever way the path runs.
fontc's `a_filled_stroke_keeps_its_right_side_as_glyphs_exports_it` holds
the `glyphs-stroke` crate to that.
