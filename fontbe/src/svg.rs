//! Generates an [SVG](https://learn.microsoft.com/en-us/typography/opentype/spec/svg) table.
//!
//! The frontend says which glyphs to draw in each glyph's document and in
//! what fill ([`fontir::ir::SvgGlyphs`]); this draws their outlines as the
//! font's own glyphs have them, components resolved through the IR. Each
//! document is a whole `<svg>` for one glyph, `id="glyph{gid}"`, in font
//! units with y pointing down, as the table requires.

use std::fmt::Write;

use fontdrasil::orchestration::{Access, AccessBuilder, Work};
use fontir::{
    ir::{SvgFill, SvgGlyphs},
    orchestration::WorkId as FeWorkId,
};
use kurbo::{Affine, BezPath, PathEl, Point};
use write_fonts::OtRound;

use crate::{
    error::Error,
    orchestration::{AnyWorkId, BeWork, Context, WorkId},
};

#[derive(Debug)]
struct SvgWork {}

pub fn create_svg_work() -> Box<BeWork> {
    Box::new(SvgWork {})
}

/// The outline of `glyph` placed by `transform`, components drawn in.
fn outline(
    context: &Context,
    glyph: &fontdrasil::types::GlyphName,
    transform: Affine,
    depth: usize,
    out: &mut BezPath,
) {
    // a cycle can't be a font's; stop rather than overflow
    if depth > 64 {
        return;
    }
    let ir_glyph = context.ir.get_glyph(glyph.clone());
    let instance = ir_glyph.default_instance();
    for contour in &instance.contours {
        out.extend(transform * contour.clone());
    }
    for component in &instance.components {
        outline(
            context,
            &component.base,
            transform * component.transform.to_affine(),
            depth + 1,
            out,
        );
    }
}

fn point(out: &mut String, p: Point) {
    let (x, y): (i32, i32) = (p.x.ot_round(), p.y.ot_round());
    let _ = write!(out, "{x},{y}");
}

/// SVG path data for `path`, coordinates rounded to font units.
fn path_data(path: &BezPath) -> String {
    let mut d = String::new();
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                d.push('M');
                point(&mut d, p);
            }
            PathEl::LineTo(p) => {
                d.push('L');
                point(&mut d, p);
            }
            PathEl::QuadTo(a, p) => {
                d.push('Q');
                point(&mut d, a);
                d.push(' ');
                point(&mut d, p);
            }
            PathEl::CurveTo(a, b, p) => {
                d.push('C');
                point(&mut d, a);
                d.push(' ');
                point(&mut d, b);
                d.push(' ');
                point(&mut d, p);
            }
            PathEl::ClosePath => d.push('Z'),
        }
    }
    d
}

fn fill(fill: SvgFill) -> String {
    match fill {
        SvgFill::CurrentColor => r#"fill="currentColor""#.to_string(),
        SvgFill::Color(color) => {
            let mut attrs = format!(r##"fill="#{:02X}{:02X}{:02X}""##, color.r, color.g, color.b);
            if color.a != 255 {
                let _ = write!(attrs, r#" fill-opacity="{}""#, color.a as f64 / 255.0);
            }
            attrs
        }
    }
}

/// The SVG table: a document list with one record per glyph, in glyph id
/// order, then the documents.
fn svg_table(documents: &[(u16, String)]) -> Vec<u8> {
    const HEADER: u32 = 10;
    let list_len = 2 + 12 * documents.len() as u32;
    let mut table = Vec::new();
    table.extend(0u16.to_be_bytes()); // version
    table.extend(HEADER.to_be_bytes()); // svgDocumentListOffset
    table.extend(0u32.to_be_bytes()); // reserved
    table.extend((documents.len() as u16).to_be_bytes());
    let mut offset = list_len;
    for (gid, document) in documents {
        table.extend(gid.to_be_bytes());
        table.extend(gid.to_be_bytes());
        table.extend(offset.to_be_bytes()); // from the start of the list
        table.extend((document.len() as u32).to_be_bytes());
        offset += document.len() as u32;
    }
    for (_, document) in documents {
        table.extend(document.as_bytes());
    }
    table
}

fn documents(context: &Context, svg: &SvgGlyphs) -> Vec<(u16, String)> {
    let glyph_order = context.ir.glyph_order.get();
    let mut documents = Vec::with_capacity(svg.glyphs.len());
    for (gid, name) in glyph_order.iter() {
        let Some(paths) = svg.glyphs.get(name) else {
            continue;
        };
        let gid = gid.to_u32() as u16;
        let mut document = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" id="glyph{gid}">"#);
        for path in paths {
            let mut outlines = BezPath::new();
            for (part, transform) in &path.parts {
                outline(context, part, Affine::FLIP_Y * *transform, 0, &mut outlines);
            }
            if outlines.elements().is_empty() {
                continue;
            }
            let _ = write!(
                document,
                r#"<path {} d="{}"/>"#,
                fill(path.fill),
                path_data(&outlines)
            );
        }
        document.push_str("</svg>");
        documents.push((gid, document));
    }
    documents
}

impl Work<Context, AnyWorkId, Error> for SvgWork {
    fn id(&self) -> AnyWorkId {
        WorkId::Svg.into()
    }

    fn read_access(&self) -> Access<AnyWorkId> {
        AccessBuilder::new()
            .variant(FeWorkId::PaintGraph)
            .variant(FeWorkId::GlyphOrder)
            .variant(FeWorkId::ALL_GLYPHS)
            .build()
    }

    /// Generate [SVG](https://learn.microsoft.com/en-us/typography/opentype/spec/svg)
    #[tracing::instrument(name = "fontbe::SvgWork::exec", skip_all)]
    fn exec(&self, context: &Context) -> Result<(), Error> {
        let Some(paint_graph) = context.ir.paint_graph.try_get() else {
            return Ok(());
        };
        let Some(svg) = &paint_graph.svg else {
            return Ok(());
        };
        let documents = documents(context, svg);
        if !documents.is_empty() {
            context.svg.set(svg_table(&documents));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_data_rounds_to_font_units() {
        let mut path = BezPath::new();
        path.move_to((0.4, -0.6));
        path.line_to((10.5, 0.0));
        path.curve_to((1.0, 2.0), (3.0, 4.0), (5.0, 6.0));
        path.close_path();
        assert_eq!(path_data(&path), "M0,-1L11,0C1,2 3,4 5,6Z");
    }

    #[test]
    fn an_opaque_color_has_no_opacity() {
        let color = fontir::ir::Color {
            r: 0x89,
            g: 0x6C,
            b: 0xE5,
            a: 255,
        };
        assert_eq!(fill(SvgFill::Color(color)), r##"fill="#896CE5""##);
        assert_eq!(
            fill(SvgFill::Color(fontir::ir::Color { a: 51, ..color })),
            r##"fill="#896CE5" fill-opacity="0.2""##
        );
    }

    #[test]
    fn the_table_lists_each_document_from_the_list() {
        let table = svg_table(&[(1, "<a/>".into()), (3, "<bb/>".into())]);
        // header, then the list: 2 records of 12 bytes after its count
        assert_eq!(&table[..10], &[0, 0, 0, 0, 0, 10, 0, 0, 0, 0]);
        assert_eq!(&table[10..12], &[0, 2]);
        // first record: gids 1..1, offset 26 (2 + 24), length 4
        assert_eq!(&table[12..24], &[0, 1, 0, 1, 0, 0, 0, 26, 0, 0, 0, 4]);
        assert_eq!(&table[24..36], &[0, 3, 0, 3, 0, 0, 0, 30, 0, 0, 0, 5]);
        assert_eq!(&table[36..], b"<a/><bb/>");
    }
}
