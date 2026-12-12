# StrokeProbe

A generated Glyphs 3 file in which each glyph isolates one rule of how Glyphs
expands a stroked path (`strokeWidth`, `strokeHeight`,
`lineCapStart`/`lineCapEnd`, `strokePos`, `fill` in a path's `attr`) into an
outline. Nothing here derives from any font; `generate.py` writes
`StrokeProbe.glyphs`.

`StrokeProbe-Glyphs35.outlines.json` is the oracle: Glyphs 3.5 (3532)'s own
export of the file, through glyphs-cli with overlap removal off and no
plug-ins, dumped as pen operations per glyph. fontc's
`every_stroke_probe_matches_the_glyphs_export` holds the `glyphs-stroke` crate
to it: the same contours, everywhere within 5 units (Glyphs fits each offset
segment with one cubic, which strays up to ~4.6 units from the true offset;
the crate fits to half a unit).

The fixture comes from fontgit, whose engine draws strokes with the same
crate.
