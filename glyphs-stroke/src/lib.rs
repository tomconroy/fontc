//! Expanding Glyphs path strokes into outlines.
//!
//! A Glyphs path can carry a stroke in its `attr` dict: the file stores the
//! centerline and Glyphs draws (and exports) the outline around it. The rules
//! were measured against Glyphs 3.5 exports of the `StrokeProbe` fixture, and
//! the fontc test that builds it holds this code to that export within a few
//! units:
//!
//! - the offset at a point is the path's unit left normal scaled per axis,
//!   `(nx · width/2, ny · height/2)` — so a vertical stroke is `width` thick and
//!   a horizontal one `height` thick. Not an elliptical nib;
//! - `strokePos` 1 puts the whole stroke on the path's left, -1 on its right;
//! - corners are mitred, and bevelled past a limit; on the inside of a corner
//!   the two offsets are cut where they cross;
//! - caps: 0 butt, 1 round (a semicircle across the stroke end), 2 round inset
//!   (the path shortened by 0.9 of the half-thickness first, so the cap
//!   overshoots the node by a tenth of it), 3 square (extended by the
//!   half-thickness), 4 cut along whichever axis is nearer the butt cut;
//! - a closed path becomes a ring (outer contour counter-clockwise, inner
//!   clockwise), or its outer edge alone when it is also filled;
//! - the small loops an offset folds into where the path turns tighter than
//!   the stroke is thick are cut out.
//!
//! Glyphs fits each offset segment with one cubic of its own; this crate fits
//! adaptively to half a unit, so the outline matches Glyphs' to within a few
//! units but not node for node.
//!
//! Two crates expand strokes with this code: fontc, which compiles the
//! outline, and fontgit's engine, which draws it, so the two agree.
//!
//! # Several masters
//!
//! [`expand`] fits each path on its own, so two masters of one path can come
//! out with different numbers of nodes. [`expand_compatible`] expands the
//! masters of a path together so that they interpolate: each offset is fitted
//! with the same subdivisions in every master, each corner gets as many nodes
//! as the master that needs most, and whatever a master cuts away (an inside
//! corner, a loop, a trimmed cap) collapses to a point instead of going. When
//! the masters still can't be made to match it says why.

mod geom;
mod stroker;

use std::fmt;

/// A point, `(x, y)` in font units.
pub type Point = (f64, f64);

/// The type of a path node, as Glyphs writes it (smoothness doesn't matter
/// to a stroke).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NodeKind {
    /// An on-curve node ending a straight segment.
    Line,
    /// An on-curve node ending a cubic segment.
    Curve,
    /// An on-curve node ending a quadratic segment.
    QCurve,
    /// A handle.
    OffCurve,
}

/// A node of a centerline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Node {
    pub x: f64,
    pub y: f64,
    pub kind: NodeKind,
}

impl Node {
    pub fn new(x: f64, y: f64, kind: NodeKind) -> Self {
        Node { x, y, kind }
    }
}

/// A path's stroke: the path's `attr` keys `strokeWidth`, `strokeHeight`,
/// `lineCapStart`, `lineCapEnd`, `strokePos` and `fill`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stroke {
    /// `strokeWidth`: the thickness across a vertical stroke.
    pub width: f64,
    /// `strokeHeight`: the thickness across a horizontal stroke (Glyphs uses
    /// the width when there is none).
    pub height: f64,
    /// `lineCapStart`: 0 butt, 1 round, 2 round inset, 3 square, 4 cut along
    /// the nearer axis.
    pub cap_start: i64,
    /// `lineCapEnd`, as `cap_start`.
    pub cap_end: i64,
    /// `strokePos`: 0 centered on the path, 1 entirely on its left, -1 on
    /// its right.
    pub position: f64,
    /// `fill`: a closed path is filled, so only its outer edge is drawn.
    pub fill: bool,
}

impl Stroke {
    /// Why this stroke can't be expanded as Glyphs would, if it can't: a
    /// thickness that isn't positive, a cap kind Glyphs doesn't have, or a
    /// position past either side.
    ///
    /// [`expand`] draws any stroke (an unknown cap as a butt), as a viewer
    /// should; a compiler should refuse these instead.
    pub fn unsupported(&self) -> Option<String> {
        if !(self.width.is_finite() && self.width > 0.0) {
            return Some(format!("stroke width {}", self.width));
        }
        if !(self.height.is_finite() && self.height > 0.0) {
            return Some(format!("stroke height {}", self.height));
        }
        for (name, cap) in [("start", self.cap_start), ("end", self.cap_end)] {
            if !(0..=4).contains(&cap) {
                return Some(format!("line cap {cap} at its {name} (Glyphs has 0 to 4)"));
            }
        }
        if !(self.position.is_finite() && (-1.0..=1.0).contains(&self.position)) {
            return Some(format!("stroke position {}", self.position));
        }
        None
    }
}

/// One segment of an outline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Segment {
    Line(Point, Point),
    /// Start, two handles, end.
    Cubic(Point, Point, Point, Point),
}

impl Segment {
    /// Where the segment starts.
    pub fn start(&self) -> Point {
        match *self {
            Segment::Line(a, _) | Segment::Cubic(a, _, _, _) => a,
        }
    }

    /// Where the segment ends.
    pub fn end(&self) -> Point {
        match *self {
            Segment::Line(_, b) | Segment::Cubic(_, _, _, b) => b,
        }
    }
}

/// A closed outline contour: each segment starts where the one before it
/// ends, and the last ends where the first starts.
pub type Contour = Vec<Segment>;

/// The outline contours `stroke` draws around the centerline `nodes` (closed
/// when `closed`, its start node last, as Glyphs writes it). Empty when the
/// path has nothing to stroke (no segment of any length).
pub fn expand(nodes: &[Node], closed: bool, stroke: &Stroke) -> Vec<Contour> {
    stroker::expand(nodes, closed, stroke)
}

/// One master's copy of a stroked path, for [`expand_compatible`].
#[derive(Clone, Copy, Debug)]
pub struct StrokedPath<'a> {
    pub nodes: &'a [Node],
    pub closed: bool,
    pub stroke: Stroke,
}

/// Why the masters of a stroked path can't be expanded compatibly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Incompatible {
    /// The centerlines differ in their nodes, or one is closed and another
    /// open.
    Paths,
    /// The masters' strokes differ in something other than their thickness;
    /// names it.
    Stroke(&'static str),
    /// A segment has no length in some masters but not in others.
    Degenerate,
    /// A filled closed path runs clockwise in some masters and
    /// counter-clockwise in others.
    Direction,
    /// The expanded outlines still differ in their contours or nodes.
    Outline,
}

impl fmt::Display for Incompatible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Incompatible::Paths => write!(f, "its centerlines aren't compatible"),
            Incompatible::Stroke(what) => write!(f, "its masters' {what} differ"),
            Incompatible::Degenerate => {
                write!(
                    f,
                    "a segment has no length in some masters but not in others"
                )
            }
            Incompatible::Direction => {
                write!(
                    f,
                    "it is filled and turns one way in some masters, the other way in others"
                )
            }
            Incompatible::Outline => {
                write!(
                    f,
                    "its outlines don't come out with the same contours and nodes"
                )
            }
        }
    }
}

impl std::error::Error for Incompatible {}

/// The outlines of one path's masters, expanded so that they interpolate:
/// every master gets the same contours, made of the same kinds of segments in
/// the same order. Each master's outline draws what [`expand`] draws for it,
/// within the fitting tolerance, though it can have more nodes, some of them
/// on top of each other.
///
/// One master is expanded as [`expand`] does.
pub fn expand_compatible(masters: &[StrokedPath]) -> Result<Vec<Vec<Contour>>, Incompatible> {
    stroker::expand_compatible(masters)
}
