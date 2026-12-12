# glyphs-stroke

Expands Glyphs path strokes into outlines.

A Glyphs path can carry a stroke in its `attr` dict (`strokeWidth`,
`strokeHeight`, `lineCapStart`, `lineCapEnd`, `strokePos`, `fill`): the file
stores the line the stroke follows, and Glyphs exports the outline around it.
This crate draws that outline, to rules measured against Glyphs 3.5's own
exports (the `StrokeProbe` fixture in `resources/testdata/glyphs3/`), and
expands the masters of a stroke so that they interpolate.

It has no dependencies. glyphs2fontir uses it to compile stroked sources, and
fontgit's engine uses the same code to draw them, so the two agree.
