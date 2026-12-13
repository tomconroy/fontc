//! The SVG table Glyphs exports for an instance that sets `Export SVG Table`.
//!
//! Read off Glyphs 3.5 and 4.1.1's exports of a source whose glyphs draw
//! with palette layers (the synthetic `ColorExportParameters.glyphs` has
//! the colour cases):
//!
//! * every glyph that draws gets a document, one `<path>` per fill, back to
//!   front;
//! * a glyph with palette layers draws each non-empty one in its order, in
//!   the instance's SVG palette's color, the foreground layer (`*`) in
//!   `currentColor`;
//! * a glyph without palette layers draws its components in order: a
//!   component whose glyph has color draws that glyph's paths where it
//!   stands, and the others (with the glyph's own contours) are drawn in
//!   `currentColor`, each run of them as one path;
//! * a glyph whose name starts with `_` gets no document, even one that
//!   exports, and nor does
//!   one whose drawing 'Rename Glyphs' took from a glyph that doesn't
//!   export ([`Glyph::drawing_exports`]).
//!
//! The paths name the glyphs whose outlines they draw (a palette layer is
//! the glyph [`crate::toir`] split off for it), so the backend draws what the
//! font's own glyphs draw, strokes expanded and components resolved.

use std::collections::HashMap;

use fontir::ir::{Color, SvgFill, SvgGlyphs, SvgPath};
use glyphs_reader::{Glyph, Shape};
use indexmap::IndexMap;
use kurbo::Affine;
use log::warn;
use smol_str::SmolStr;

use crate::toir::{FontInfo, to_ir_color};

/// The palette index of the foreground color.
const FOREGROUND: i64 = 0xFFFF;

struct SvgBuilder<'a> {
    font_info: &'a FontInfo,
    palette: Vec<Color>,
    default_master_id: &'a str,
    /// Whether each glyph has color, itself or through a component
    colored: HashMap<SmolStr, bool>,
}

impl SvgBuilder<'_> {
    fn glyph(&self, name: &str) -> Option<&Glyph> {
        self.font_info.font.glyphs.get(name)
    }

    fn shapes(&self, name: &str) -> &[Shape] {
        self.glyph(name)
            .and_then(|glyph| {
                glyph
                    .layers
                    .iter()
                    .find(|layer| layer.layer_id == self.default_master_id)
            })
            .map(|layer| layer.shapes.as_slice())
            .unwrap_or_default()
    }

    /// The glyphs split off `name` for its palette layers.
    fn palette_layers(&self, name: &str) -> &[SmolStr] {
        self.font_info
            .color_glyphs
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn is_colored(&mut self, name: &SmolStr) -> bool {
        if let Some(colored) = self.colored.get(name) {
            return *colored;
        }
        // a component cycle is not color
        self.colored.insert(name.clone(), false);
        let colored = !self.palette_layers(name).is_empty() || {
            let components: Vec<SmolStr> = self
                .shapes(name)
                .iter()
                .filter_map(|shape| match shape {
                    Shape::Component(component) => Some(component.name.clone()),
                    Shape::Path(_) => None,
                })
                .collect();
            components.iter().any(|c| self.is_colored(c))
        };
        self.colored.insert(name.clone(), colored);
        colored
    }

    fn fill(&self, layer_glyph: &str) -> SvgFill {
        let index = self
            .glyph(layer_glyph)
            .and_then(|glyph| {
                glyph
                    .layers
                    .iter()
                    .find(|layer| layer.layer_id == self.default_master_id)
            })
            .and_then(|layer| layer.attributes.color_palette)
            .unwrap_or(FOREGROUND);
        if index == FOREGROUND {
            return SvgFill::CurrentColor;
        }
        match usize::try_from(index)
            .ok()
            .and_then(|i| self.palette.get(i))
        {
            Some(color) => SvgFill::Color(*color),
            None => {
                warn!(
                    "{layer_glyph}: palette index {index} is not in the SVG palette; drawn in the text color"
                );
                SvgFill::CurrentColor
            }
        }
    }

    /// The paths that draw `name` placed by `transform`.
    fn paths(&mut self, name: &SmolStr, transform: Affine, out: &mut Vec<SvgPath>) {
        let layers = self.palette_layers(name).to_vec();
        if !layers.is_empty() {
            out.extend(layers.iter().map(|layer| SvgPath {
                fill: self.fill(layer),
                parts: vec![(layer.as_str().into(), transform)],
            }));
            return;
        }
        let shapes = self.shapes(name).to_vec();
        let has_contours = shapes.iter().any(|s| matches!(s, Shape::Path(_)));
        let colored_components: Vec<bool> = shapes
            .iter()
            .map(|shape| match shape {
                Shape::Component(component) => self.is_colored(&component.name),
                Shape::Path(_) => false,
            })
            .collect();
        if !colored_components.contains(&true) {
            out.push(SvgPath {
                fill: SvgFill::CurrentColor,
                parts: vec![(name.as_str().into(), transform)],
            });
            return;
        }
        let mut plain: Vec<(fontdrasil::types::GlyphName, Affine)> = Vec::new();
        let flush = |plain: &mut Vec<_>, out: &mut Vec<SvgPath>| {
            if !plain.is_empty() {
                out.push(SvgPath {
                    fill: SvgFill::CurrentColor,
                    parts: std::mem::take(plain),
                });
            }
        };
        for (shape, colored) in shapes.iter().zip(colored_components) {
            let Shape::Component(component) = shape else {
                continue;
            };
            let placed = transform * component.transform;
            if colored {
                flush(&mut plain, out);
                self.paths(&component.name, placed, out);
            } else if !component.smart_component_values.is_empty() {
                // a smart component's outline is its user's, not its own
                warn!(
                    "{name}: smart component {} beside color components is not drawn in the SVG table",
                    component.name
                );
            } else {
                plain.push((component.name.as_str().into(), placed));
            }
        }
        flush(&mut plain, out);
        if has_contours {
            // the backend draws a glyph whole, so a glyph's own contours
            // can't be drawn apart from its components
            warn!("{name}: contours beside color components are not drawn in the SVG table");
        }
    }
}

/// The SVG documents of every glyph the font exports, drawn with the source's
/// palette at `palette_index`.
pub(crate) fn svg_glyphs(font_info: &FontInfo, palette_index: usize) -> SvgGlyphs {
    let font = &font_info.font;
    let palettes = font.color_palettes();
    let palette = palettes
        .and_then(|palettes| {
            palettes.get(palette_index).or_else(|| {
                warn!("no color palette {palette_index} for the SVG table; using the first");
                palettes.first()
            })
        })
        .map(|palette| palette.iter().copied().map(to_ir_color).collect())
        .unwrap_or_default();
    let mut builder = SvgBuilder {
        font_info,
        palette,
        default_master_id: font.default_master().id.as_str(),
        colored: HashMap::new(),
    };
    let mut glyphs = IndexMap::new();
    for name in font.glyph_order.iter() {
        let Some(glyph) = font.glyphs.get(name) else {
            continue;
        };
        if !glyph.export || !glyph.drawing_exports || name.starts_with('_') {
            continue;
        }
        if builder.palette_layers(name).is_empty() && builder.shapes(name).is_empty() {
            continue;
        }
        let mut paths = Vec::new();
        builder.paths(name, Affine::IDENTITY, &mut paths);
        if !paths.is_empty() {
            glyphs.insert(name.as_str().into(), paths);
        }
    }
    SvgGlyphs { glyphs }
}
