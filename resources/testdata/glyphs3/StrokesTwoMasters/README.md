# StrokesTwoMasters

A two-master (wght 400 and 700) Glyphs 3 source in which every glyph strokes
one path, written by `generate.py` (nothing derives from any font). Fitted
alone, each glyph's masters expand to outlines with different nodes: an S
whose offsets curve hard, a hook whose Bold stroke folds a loop, a corner cut
on the inside in Bold and mitred in Light, a round inset cap that trims a
whole segment in Bold, a ring, and a bowl stroked on one side with square and
cut caps. A variable font of it needs the masters expanded compatibly. The
Medium instance sits between the masters.

## What Glyphs exports

These are the exports from Glyphs 3.5 (3532) and 4.1.1 (4108):

- **Variable font:**
  - Glyphs 3.5 exports the variable TTF without a warning. Its outlines are a compatible expansion of its own, with point counts that match no static.
  - Glyphs 3.5 can't export a CFF2 variable font.
  - Glyphs 4.1 refuses the variable font: "These glyphs are not compatible: hook, inset".
  - fontc builds it, as 3.5 does.
- **Statics:**
  - Each static is the instance's own centerline, interpolated and then stroked. Medium's point counts match neither master's.
  - A stroke attribute that some master leaves out is left out of the instance. Light gives no `strokeHeight`, so Medium's ring takes its width, 75, as its height, not 95.
  - fontc's `--instance` does the same (`fontir::instance::pin_glyph`). The `a_stroked_static_is_drawn_as_glyphs_exports_it` test holds Light, Medium and Bold to Glyphs 3.5's bounds.
