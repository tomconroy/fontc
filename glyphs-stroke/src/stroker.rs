//! The expansion. [`expand`] is fontgit's engine's own stroker, moved here
//! unchanged; every step also takes a [`Ctx`], which in compatible mode (see
//! [`expand_compatible`]) records and replays the choices that decide how
//! many nodes an outline gets.

use std::collections::BTreeMap;

use crate::geom::*;
use crate::{Contour, Incompatible, Node, NodeKind, Segment as Seg, Stroke, StrokedPath};

/// The quarter-circle handle ratio.
const KAPPA: f64 = 0.552_284_749_8;
/// How far (font units) a fitted offset curve may stray from the true offset.
const TOLERANCE: f64 = 0.5;
/// Subdivisions per source segment stop here, tolerance or not.
const MAX_DEPTH: u32 = 6;
/// A miter reaching further than this many half-thicknesses from its node is
/// bevelled instead (the probes' sharpest corner mitres at ~14).
const MITER_LIMIT: f64 = 32.0;
/// How many times [`expand_compatible`] replans before giving up.
const ROUNDS: usize = 4;

/// Which side of the path an offset runs along.
type SideId = u8;
const RIGHT: SideId = 0;
const LEFT: SideId = 1;

/// The choices that decide how many segments an outline gets, by side and by
/// centerline segment or joint.
#[derive(Clone, Debug, Default, PartialEq)]
struct Plan {
    /// Where each curved segment's offset is split for fitting: the end
    /// parameter of every piece, in order (the last is 1).
    fits: BTreeMap<(SideId, usize), Vec<f64>>,
    /// How many lines each joint adds: 2 for a miter, 1 for a bevel, 0 where
    /// the offsets meet or are cut where they cross.
    joints: BTreeMap<(SideId, usize), usize>,
}

impl Plan {
    /// The plan that fits every master: every master's splits, and each
    /// joint's most lines.
    fn merge(&mut self, other: &Plan) {
        for (key, ends) in &other.fits {
            let mine = self.fits.entry(*key).or_default();
            mine.extend(ends.iter().copied());
            mine.sort_by(f64::total_cmp);
            // the parameters are dyadic fractions, exact in an f64
            mine.dedup();
        }
        for (key, lines) in &other.joints {
            let mine = self.joints.entry(*key).or_default();
            *mine = (*mine).max(*lines);
        }
    }
}

/// How one expansion runs.
#[derive(Default)]
struct Ctx<'p> {
    /// Compatible mode: keep every segment, collapsing what [`expand`] would
    /// remove, and don't tidy.
    compat: bool,
    /// The plan to follow, in compatible mode.
    plan: Option<&'p Plan>,
    /// The choices this expansion made.
    record: Plan,
    /// A joint needed more lines than the plan gave it.
    overflow: bool,
    /// Compatible mode: which centerline segments to keep, instead of
    /// dropping the ones with no length.
    keep: Option<&'p [bool]>,
    /// Whether a filled closed path runs counter-clockwise.
    filled_ccw: Option<bool>,
}

impl Seg {
    fn at(&self, t: f64) -> V {
        match *self {
            Seg::Line(a, b) => lerp(a, b, t),
            Seg::Cubic(p0, c1, c2, p3) => {
                let u = 1.0 - t;
                add(
                    add(scale(p0, u * u * u), scale(c1, 3.0 * u * u * t)),
                    add(scale(c2, 3.0 * u * t * t), scale(p3, t * t * t)),
                )
            }
        }
    }

    fn deriv(&self, t: f64) -> V {
        match *self {
            Seg::Line(a, b) => sub(b, a),
            Seg::Cubic(p0, c1, c2, p3) => {
                let u = 1.0 - t;
                add(
                    add(
                        scale(sub(c1, p0), 3.0 * u * u),
                        scale(sub(c2, c1), 6.0 * u * t),
                    ),
                    scale(sub(p3, c2), 3.0 * t * t),
                )
            }
        }
    }

    fn deriv2(&self, t: f64) -> V {
        match *self {
            Seg::Line(..) => (0.0, 0.0),
            Seg::Cubic(p0, c1, c2, p3) => {
                let a = add(sub(c2, scale(c1, 2.0)), p0);
                let b = add(sub(p3, scale(c2, 2.0)), c1);
                add(scale(a, 6.0 * (1.0 - t)), scale(b, 6.0 * t))
            }
        }
    }

    /// The box round its points, handles included: the curve lies inside it.
    fn bounds(&self) -> (V, V) {
        let pts: &[V] = match self {
            Seg::Line(a, b) => &[*a, *b],
            Seg::Cubic(p0, c1, c2, p3) => &[*p0, *c1, *c2, *p3],
        };
        pts.iter().fold(
            (
                (f64::INFINITY, f64::INFINITY),
                (f64::NEG_INFINITY, f64::NEG_INFINITY),
            ),
            |(lo, hi), p| {
                (
                    (lo.0.min(p.0), lo.1.min(p.1)),
                    (hi.0.max(p.0), hi.1.max(p.1)),
                )
            },
        )
    }

    /// The unit tangent at `t`, looking just inside the segment where a
    /// handle sits on its node, and along the chord when there is none.
    fn tangent(&self, t: f64) -> V {
        let d = self.deriv(t);
        if len(d) > 1e-9 {
            return norm(d);
        }
        let inside = if t < 0.5 { t + 1e-3 } else { t - 1e-3 };
        let d = self.deriv(inside);
        if len(d) > 1e-9 {
            return norm(d);
        }
        norm(sub(self.end(), self.start()))
    }

    fn reversed(&self) -> Seg {
        match *self {
            Seg::Line(a, b) => Seg::Line(b, a),
            Seg::Cubic(p0, c1, c2, p3) => Seg::Cubic(p3, c2, c1, p0),
        }
    }

    fn split(&self, t: f64) -> (Seg, Seg) {
        match *self {
            Seg::Line(a, b) => {
                let m = lerp(a, b, t);
                (Seg::Line(a, m), Seg::Line(m, b))
            }
            Seg::Cubic(p0, c1, c2, p3) => {
                let (l, r) = split_cubic(p0, c1, c2, p3, t);
                (
                    Seg::Cubic(l[0], l[1], l[2], l[3]),
                    Seg::Cubic(r[0], r[1], r[2], r[3]),
                )
            }
        }
    }

    fn with_start(&self, p: V) -> Seg {
        match *self {
            Seg::Line(_, b) => Seg::Line(p, b),
            Seg::Cubic(a, c1, c2, b) => Seg::Cubic(p, add(c1, sub(p, a)), c2, b),
        }
    }

    /// The same kind of segment, shrunk to the point `p`.
    fn collapsed(&self, p: V) -> Seg {
        match *self {
            Seg::Line(..) => Seg::Line(p, p),
            Seg::Cubic(..) => Seg::Cubic(p, p, p, p),
        }
    }

    /// Cumulative chord lengths at `SAMPLES` even parameter steps.
    fn lengths(&self) -> Vec<f64> {
        const SAMPLES: usize = 64;
        let mut out = Vec::with_capacity(SAMPLES + 1);
        let mut total = 0.0;
        let mut prev = self.start();
        out.push(0.0);
        for i in 1..=SAMPLES {
            let p = self.at(i as f64 / SAMPLES as f64);
            total += dist(prev, p);
            out.push(total);
            prev = p;
        }
        out
    }

    fn length(&self) -> f64 {
        *self.lengths().last().unwrap_or(&0.0)
    }

    /// The parameter `d` along the segment's length from its start.
    fn t_at_length(&self, d: f64) -> f64 {
        let lengths = self.lengths();
        let steps = (lengths.len() - 1) as f64;
        for i in 1..lengths.len() {
            if lengths[i] >= d {
                let span = lengths[i] - lengths[i - 1];
                let frac = if span > 0.0 {
                    (d - lengths[i - 1]) / span
                } else {
                    0.0
                };
                return ((i - 1) as f64 + frac) / steps;
            }
        }
        1.0
    }

    fn is_degenerate(&self) -> bool {
        match *self {
            Seg::Line(a, b) => dist(a, b) < 1e-6,
            Seg::Cubic(p0, c1, c2, p3) => {
                dist(p0, p3) < 1e-6 && dist(p0, c1) < 1e-6 && dist(p0, c2) < 1e-6
            }
        }
    }
}

pub(crate) fn expand(nodes: &[Node], closed: bool, stroke: &Stroke) -> Vec<Contour> {
    expand_with(nodes, closed, stroke, &mut Ctx::default())
}

pub(crate) fn expand_compatible(
    masters: &[StrokedPath],
) -> Result<Vec<Vec<Contour>>, Incompatible> {
    let Some((first, rest)) = masters.split_first() else {
        return Ok(Vec::new());
    };
    if rest.is_empty() {
        return Ok(vec![expand(first.nodes, first.closed, &first.stroke)]);
    }
    let kinds = |m: &StrokedPath| m.nodes.iter().map(|n| n.kind).collect::<Vec<_>>();
    if rest
        .iter()
        .any(|m| m.closed != first.closed || kinds(m) != kinds(first))
    {
        return Err(Incompatible::Paths);
    }
    let (a, attrs) = (first.stroke, rest.iter().map(|m| m.stroke));
    for b in attrs {
        let differ = if a.cap_start != b.cap_start {
            Some("start caps")
        } else if a.cap_end != b.cap_end {
            Some("end caps")
        } else if a.position != b.position {
            Some("stroke positions")
        } else if a.fill != b.fill {
            Some("fills")
        } else {
            None
        };
        if let Some(what) = differ {
            return Err(Incompatible::Stroke(what));
        }
    }

    // A segment of no length is dropped where every master has it so, and is
    // an error where only some do: its offset has no direction.
    let degenerate: Vec<Vec<bool>> = masters
        .iter()
        .map(|m| {
            segments_all(m.nodes, m.closed)
                .iter()
                .map(Seg::is_degenerate)
                .collect()
        })
        .collect();
    if degenerate.iter().any(|d| d != &degenerate[0]) {
        return Err(Incompatible::Degenerate);
    }
    let keep: Vec<bool> = degenerate[0].iter().map(|d| !d).collect();

    // Expand every master free, then again to the plan all of them fit,
    // until no joint needs more lines than the plan gives it.
    let mut plan: Option<Plan> = None;
    for _ in 0..ROUNDS {
        let mut merged = plan.clone().unwrap_or_default();
        let mut overflow = false;
        let mut outlines = Vec::with_capacity(masters.len());
        let mut directions = Vec::with_capacity(masters.len());
        for m in masters {
            let mut ctx = Ctx {
                compat: true,
                plan: plan.as_ref(),
                keep: Some(&keep),
                ..Default::default()
            };
            outlines.push(expand_with(m.nodes, m.closed, &m.stroke, &mut ctx));
            merged.merge(&ctx.record);
            overflow |= ctx.overflow;
            directions.push(ctx.filled_ccw);
        }
        if directions.iter().any(|d| d != &directions[0]) {
            return Err(Incompatible::Direction);
        }
        if plan.is_some() && !overflow {
            let shape = |o: &Vec<Contour>| {
                o.iter()
                    .map(|c| {
                        c.iter()
                            .map(|s| matches!(s, Seg::Cubic(..)))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            if outlines.iter().any(|o| shape(o) != shape(&outlines[0])) {
                return Err(Incompatible::Outline);
            }
            return Ok(outlines);
        }
        plan = Some(merged);
    }
    Err(Incompatible::Outline)
}

fn expand_with(nodes: &[Node], closed: bool, stroke: &Stroke, ctx: &mut Ctx) -> Vec<Contour> {
    let mut segs = segments(nodes, closed, ctx.keep);
    if segs.is_empty() {
        return Vec::new();
    }
    let half = (stroke.width / 2.0, stroke.height / 2.0);
    // The two sides' offsets, as multiples of the scaled normal: centered
    // strokes go one half-thickness each way, `strokePos` ±1 puts both
    // half-thicknesses on one side and runs the other side along the path.
    let left = 1.0 + stroke.position;
    let right = -(1.0 - stroke.position);
    let limit = MITER_LIMIT * half.0.max(half.1);

    if closed {
        // The right side runs with the path and the left side against it:
        // whichever way the path turns, the outer edge then runs
        // counter-clockwise and the inner clockwise, and a path that crosses
        // itself (a figure 8) keeps both counters open, as Glyphs draws it.
        let right_side = side(&segs, right, half, true, limit, ctx, RIGHT);
        let left_reversed: Vec<Seg> = side(&segs, left, half, true, limit, ctx, LEFT)
            .iter()
            .rev()
            .map(Seg::reversed)
            .collect();
        let out = if !stroke.fill {
            vec![right_side, left_reversed]
        } else if area(&segs) >= 0.0 {
            // Filled: the right side alone, whichever way the path runs —
            // for a centered stroke on a counter-clockwise path that is the
            // outer edge, and with `strokePos` 1 it is the path itself (a
            // clockwise one too: Glyphs fills a clockwise path stroked
            // outward to the path, not to the stroke's outer edge). Turned
            // to run counter-clockwise, as an outer contour does.
            ctx.filled_ccw = Some(true);
            vec![right_side]
        } else {
            ctx.filled_ccw = Some(false);
            vec![right_side.iter().rev().map(Seg::reversed).collect()]
        };
        return out.into_iter().filter(|s| !s.is_empty()).collect();
    }

    // A round inset cap draws its semicircle on a path shortened by 0.9 of
    // the half-thickness at that end. A path too short for both trims keeps
    // its length.
    let start_r = len(scaled_normal(&segs[0], 0.0, half));
    let end_r = len(scaled_normal(&segs[segs.len() - 1], 1.0, half));
    let trim_start = if stroke.cap_start == 2 {
        0.9 * start_r
    } else {
        0.0
    };
    let trim_end = if stroke.cap_end == 2 {
        0.9 * end_r
    } else {
        0.0
    };
    let total: f64 = segs.iter().map(Seg::length).sum();
    if trim_start + trim_end > 0.0 && total > trim_start + trim_end + 1.0 {
        trim_front(&mut segs, trim_start, ctx.compat);
        segs = segs.iter().rev().map(Seg::reversed).collect();
        trim_front(&mut segs, trim_end, ctx.compat);
        segs = segs.iter().rev().map(Seg::reversed).collect();
    }

    // A trim keeps, in compatible mode, the segments it cut away, shrunk to a
    // point: the caps face along the first and last that kept their length.
    let (first, last) = if ctx.compat {
        let solid = |s: &&Seg| !s.is_degenerate();
        (
            *segs.iter().find(solid).unwrap_or(&segs[0]),
            *segs
                .iter()
                .rev()
                .find(solid)
                .unwrap_or(&segs[segs.len() - 1]),
        )
    } else {
        (segs[0], segs[segs.len() - 1])
    };
    let right_side = side(&segs, right, half, false, limit, ctx, RIGHT);
    let left_side = side(&segs, left, half, false, limit, ctx, LEFT);
    let (Some(r0), Some(r1)) = (right_side.first(), right_side.last()) else {
        return Vec::new();
    };
    let (Some(l0), Some(l1)) = (left_side.first(), left_side.last()) else {
        return Vec::new();
    };

    // Counter-clockwise, as Glyphs exports it: out along the right side, round
    // the end, back along the left side, round the start.
    let mut contour: Vec<Seg> = right_side.clone();
    contour.extend(cap(
        stroke.cap_end,
        r1.end(),
        l1.end(),
        last.end(),
        last.tangent(1.0),
    ));
    contour.extend(left_side.iter().rev().map(Seg::reversed));
    contour.extend(cap(
        stroke.cap_start,
        l0.start(),
        r0.start(),
        first.start(),
        scale(first.tangent(0.0), -1.0),
    ));
    if ctx.compat {
        vec![contour]
    } else {
        vec![tidy_closed(contour)]
    }
}

/// The centerline's segments, in path order, without those of no length
/// (in compatible mode, those `keep` doesn't keep).
fn segments(nodes: &[Node], closed: bool, keep: Option<&[bool]>) -> Vec<Seg> {
    let all = segments_all(nodes, closed);
    match keep {
        Some(keep) => all
            .into_iter()
            .zip(keep)
            .filter_map(|(s, k)| k.then_some(s))
            .collect(),
        None => all.into_iter().filter(|s| !s.is_degenerate()).collect(),
    }
}

/// The centerline's segments, in path order. A closed path starts at its last
/// on-curve node (Glyphs keeps the start node last); quadratic runs become
/// cubics.
fn segments_all(nodes: &[Node], closed: bool) -> Vec<Seg> {
    let on_curve = |n: &Node| !matches!(n.kind, NodeKind::OffCurve);
    let order: Vec<&Node> = if closed {
        let Some(start) = nodes.iter().rposition(on_curve) else {
            return Vec::new();
        };
        (0..nodes.len())
            .map(|k| &nodes[(start + k) % nodes.len()])
            .collect()
    } else {
        let Some(start) = nodes.iter().position(on_curve) else {
            return Vec::new();
        };
        nodes[start..].iter().collect()
    };
    let mut out = Vec::new();
    let mut prev = (order[0].x, order[0].y);
    let mut offs: Vec<V> = Vec::new();
    let mut walk: Vec<&Node> = order[1..].to_vec();
    if closed {
        walk.push(order[0]);
    }
    for n in walk {
        let p = (n.x, n.y);
        if !on_curve(n) {
            offs.push(p);
            continue;
        }
        let quadratic = matches!(n.kind, NodeKind::QCurve);
        out.extend(segment(prev, &offs, p, quadratic));
        offs.clear();
        prev = p;
    }
    out
}

/// The segment(s) from `p0` through handles `offs` to `p3`.
fn segment(p0: V, offs: &[V], p3: V, quadratic: bool) -> Vec<Seg> {
    let quad = |a: V, q: V, b: V| Seg::Cubic(a, lerp(a, q, 2.0 / 3.0), lerp(b, q, 2.0 / 3.0), b);
    match offs {
        [] => vec![Seg::Line(p0, p3)],
        [q] => vec![quad(p0, *q, p3)],
        [c1, c2] if !quadratic => vec![Seg::Cubic(p0, *c1, *c2, p3)],
        _ if quadratic => {
            // TrueType-style: an on-curve point is implied between handles.
            let mut out = Vec::new();
            let mut a = p0;
            for (i, q) in offs.iter().enumerate() {
                let b = offs.get(i + 1).map_or(p3, |next| lerp(*q, *next, 0.5));
                out.push(quad(a, *q, b));
                a = b;
            }
            out
        }
        _ => vec![Seg::Cubic(p0, offs[0], offs[offs.len() - 1], p3)],
    }
}

/// The left normal at `t`, scaled per axis by the half-thicknesses.
fn scaled_normal(seg: &Seg, t: f64, half: V) -> V {
    let n = rot90ccw(seg.tangent(t));
    (n.0 * half.0, n.1 * half.1)
}

/// The point offset `f` scaled normals from `seg` at `t`.
fn offset_at(seg: &Seg, t: f64, f: f64, half: V) -> V {
    add(seg.at(t), scale(scaled_normal(seg, t, half), f))
}

/// The offset curve's unit direction at `t` (it is not the segment's own
/// direction once the two thicknesses differ).
fn offset_dir(seg: &Seg, t: f64, f: f64, half: V) -> V {
    let h = 1e-4;
    let a = offset_at(seg, (t - h).max(0.0), f, half);
    let b = offset_at(seg, (t + h).min(1.0), f, half);
    let d = sub(b, a);
    if len(d) > 1e-9 {
        norm(d)
    } else {
        seg.tangent(t)
    }
}

/// One side of the stroke: every segment offset by `f`, consecutive offsets
/// joined at their node — trimmed where they cross on the inside of a corner,
/// mitred (or bevelled past the limit) on the outside. A closed side also
/// joins its last segment to its first.
fn side(
    segs: &[Seg],
    f: f64,
    half: V,
    closed: bool,
    limit: f64,
    ctx: &mut Ctx,
    id: SideId,
) -> Vec<Seg> {
    let mut parts: Vec<Vec<Seg>> = segs
        .iter()
        .enumerate()
        .map(|(k, s)| {
            if ctx.compat && s.is_degenerate() {
                Vec::new()
            } else {
                offset(s, f, half, ctx, (id, k))
            }
        })
        .collect();
    if ctx.compat {
        collapse_trimmed(segs, &mut parts, ctx, id);
    }
    let n = parts.len();
    let joints = if closed { n } else { n.saturating_sub(1) };
    for i in 0..joints {
        let j = (i + 1) % n;
        let corner = segs[j].start();
        let mut next = std::mem::take(&mut parts[j]);
        join(&mut parts[i], &mut next, corner, limit, ctx, (id, i));
        if j == i {
            parts[i].extend(next);
        } else {
            parts[j] = next;
        }
    }
    let reach = 4.0 * (f.abs() * half.0.max(half.1)).max(1.0);
    let joined = remove_loops(parts.into_iter().flatten().collect(), reach, ctx.compat);
    if ctx.compat {
        joined
    } else if closed {
        tidy_closed(joined)
    } else {
        tidy(joined)
    }
}

/// Compatible mode: give each segment a trimmed cap shrank to nothing as many
/// pieces as the plan fits that segment with, shrunk to where the side goes
/// on from (or, at the path's end, where it stops).
fn collapse_trimmed(segs: &[Seg], parts: &mut [Vec<Seg>], ctx: &mut Ctx, id: SideId) {
    for k in 0..segs.len() {
        if !segs[k].is_degenerate() {
            continue;
        }
        let at = parts[k + 1..]
            .iter()
            .find_map(|p| p.first().map(Seg::start))
            .or_else(|| parts[..k].iter().rev().find_map(|p| p.last().map(Seg::end)))
            .unwrap_or(segs[k].start());
        let pieces = match (segs[k], ctx.plan) {
            (Seg::Cubic(..), Some(plan)) => plan.fits.get(&(id, k)).map_or(1, Vec::len),
            _ => 1,
        };
        if matches!(segs[k], Seg::Cubic(..)) {
            ctx.record.fits.insert((id, k), vec![1.0]);
        }
        parts[k] = vec![segs[k].collapsed(at); pieces];
    }
}

/// Join the offset run `prev` to the offset run `next` that follows it at the
/// path node `corner`. In compatible mode, pad the joint with lines of no
/// length to as many lines as the plan gives it.
fn join(
    prev: &mut Vec<Seg>,
    next: &mut Vec<Seg>,
    corner: V,
    limit: f64,
    ctx: &mut Ctx,
    key: (SideId, usize),
) {
    let (Some(a), Some(b)) = (prev.last().map(Seg::end), next.first().map(Seg::start)) else {
        return;
    };
    let lines = join_lines(prev, next, a, b, corner, limit, ctx.compat);
    if !ctx.compat {
        return;
    }
    let at = prev.last().map_or(a, Seg::end);
    let slots = ctx
        .plan
        .map_or(lines, |p| p.joints.get(&key).copied().unwrap_or(0));
    if lines > slots {
        ctx.overflow = true;
    }
    for _ in lines..slots {
        prev.push(Seg::Line(at, at));
    }
    let recorded = ctx.record.joints.entry(key).or_default();
    *recorded = (*recorded).max(lines);
}

/// [`join`]'s geometry: how many lines it added to `prev`.
fn join_lines(
    prev: &mut Vec<Seg>,
    next: &mut Vec<Seg>,
    a: V,
    b: V,
    corner: V,
    limit: f64,
    compat: bool,
) -> usize {
    if dist(a, b) < 0.01 {
        next[0] = next[0].with_start(a);
        return 0;
    }
    let da = end_dir(prev);
    let db = next[0].tangent(0.0);
    let miter = line_intersection(a, add(a, da), b, add(b, db));
    // On the inside of a corner the two offsets overlap: cut both where they
    // cross rather than doubling back to the miter point.
    let inside = miter.is_some_and(|ip| dot(sub(ip, a), da) < 0.0);
    if inside && trim_crossing(prev, next, compat) {
        return 0;
    }
    match miter {
        Some(ip) if dist(ip, corner) <= limit => {
            prev.push(Seg::Line(a, ip));
            prev.push(Seg::Line(ip, b));
            2
        }
        _ => {
            prev.push(Seg::Line(a, b));
            1
        }
    }
}

/// Where the end of `prev` crosses the start of `next` (searching the few
/// pieces nearest the joint), cut both there. `false` when they do not cross.
/// In compatible mode the pieces past the crossing shrink to it, and stay.
fn trim_crossing(prev: &mut Vec<Seg>, next: &mut Vec<Seg>, compat: bool) -> bool {
    const NEAR: usize = 4;
    let from = prev.len().saturating_sub(NEAR);
    for pi in (from..prev.len()).rev() {
        for ni in 0..next.len().min(NEAR) {
            if let Some((tp, tn)) = crossing(&prev[pi], &next[ni]) {
                prev[pi] = prev[pi].split(tp).0;
                let at = prev[pi].end();
                if compat {
                    for p in &mut prev[pi + 1..] {
                        *p = p.collapsed(at);
                    }
                    for p in &mut next[..ni] {
                        *p = p.collapsed(at);
                    }
                } else {
                    prev.truncate(pi + 1);
                }
                let cut = next[ni].split(tn).1.with_start(at);
                if !compat {
                    next.drain(..ni);
                }
                let first = if compat { ni } else { 0 };
                next[first] = cut;
                return true;
            }
        }
    }
    false
}

/// The parameters where `a` and `b` cross — the crossing latest along `a` —
/// from flattened copies of both.
fn crossing(a: &Seg, b: &Seg) -> Option<(f64, f64)> {
    crossings(a, b)
        .into_iter()
        .max_by(|x, y| x.0.total_cmp(&y.0))
}

/// Every parameter pair where `a` and `b` cross, from flattened copies.
fn crossings(a: &Seg, b: &Seg) -> Vec<(f64, f64)> {
    const STEPS: usize = 24;
    // Pieces whose boxes don't meet can't cross: most pairs, and the cheap
    // way out of 576 chord tests.
    let ((alo, ahi), (blo, bhi)) = (a.bounds(), b.bounds());
    let slack = 1e-6;
    if alo.0 > bhi.0 + slack
        || blo.0 > ahi.0 + slack
        || alo.1 > bhi.1 + slack
        || blo.1 > ahi.1 + slack
    {
        return Vec::new();
    }
    let pa: Vec<V> = (0..=STEPS).map(|k| a.at(k as f64 / STEPS as f64)).collect();
    let pb: Vec<V> = (0..=STEPS).map(|k| b.at(k as f64 / STEPS as f64)).collect();
    let mut out = Vec::new();
    for i in 0..STEPS {
        for j in 0..STEPS {
            let (p, r) = (pa[i], sub(pa[i + 1], pa[i]));
            let (q, s) = (pb[j], sub(pb[j + 1], pb[j]));
            let denom = r.0 * s.1 - r.1 * s.0;
            if denom.abs() < 1e-12 {
                continue;
            }
            let qp = sub(q, p);
            let u = (qp.0 * s.1 - qp.1 * s.0) / denom;
            let v = (qp.0 * r.1 - qp.1 * r.0) / denom;
            if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) {
                out.push(((i as f64 + u) / STEPS as f64, (j as f64 + v) / STEPS as f64));
            }
        }
    }
    out
}

/// Cut out the small loops an offset folds into where the path turns tighter
/// than the stroke is thick (the inside of a small rounded corner, a hook):
/// wherever the run crosses itself within `reach` of its own length, the
/// stretch between the crossings goes. A loop longer than that is drawing, not
/// an artefact, and stays. In compatible mode the stretch shrinks to the
/// crossing instead, and stays.
fn remove_loops(mut run: Vec<Seg>, reach: f64, compat: bool) -> Vec<Seg> {
    let mut lengths: Vec<f64> = run.iter().map(Seg::length).collect();
    let mut i = 0;
    while i < run.len() {
        // The furthest piece still within reach of piece i: the pieces between
        // the two are the loop, and only they count.
        let mut span = 0.0;
        let mut last = i;
        for (j, l) in lengths.iter().enumerate().skip(i + 1) {
            if span > reach {
                break;
            }
            last = j;
            span += l;
        }
        let mut cut = None;
        for j in (i + 1..=last).rev() {
            let mut hits = crossings(&run[i], &run[j]);
            // Neighbours always touch at their shared node; that is no loop.
            // In compatible mode so do pieces with only shrunk ones between.
            let neighbours = j == i + 1 || (compat && run[i + 1..j].iter().all(Seg::is_degenerate));
            if neighbours {
                hits.retain(|&(ta, tb)| !(ta > 1.0 - 1e-3 && tb < 1e-3));
            }
            if let Some(&(ta, tb)) = hits.iter().min_by(|x, y| x.0.total_cmp(&y.0)) {
                cut = Some((j, ta, tb));
                break;
            }
        }
        if let Some((j, ta, tb)) = cut {
            let head = run[i].split(ta).0;
            let tail = run[j].split(tb).1.with_start(head.end());
            if compat {
                let at = head.end();
                run[i] = head;
                for k in i + 1..j {
                    run[k] = run[k].collapsed(at);
                    lengths[k] = 0.0;
                }
                run[j] = tail;
                lengths[i] = head.length();
                lengths[j] = tail.length();
            } else {
                run.splice(i..=j, [head, tail]);
                lengths.splice(i..=j, [head.length(), tail.length()]);
            }
        }
        i += 1;
    }
    run
}

fn end_dir(part: &[Seg]) -> V {
    part.last().map_or((1.0, 0.0), |s| s.tangent(1.0))
}

/// `seg` offset by `f` scaled normals: a line stays a line, a curve is fitted
/// piecewise — adaptively, or in compatible mode where the plan splits it.
fn offset(seg: &Seg, f: f64, half: V, ctx: &mut Ctx, key: (SideId, usize)) -> Vec<Seg> {
    if f == 0.0 {
        return vec![*seg];
    }
    match *seg {
        Seg::Line(a, b) => {
            let v = scale(scaled_normal(seg, 0.0, half), f);
            vec![Seg::Line(add(a, v), add(b, v))]
        }
        Seg::Cubic(..) => {
            let mut out = Vec::new();
            let mut ends = Vec::new();
            match ctx.plan.and_then(|p| p.fits.get(&key)) {
                Some(planned) => {
                    let mut t0 = 0.0;
                    for &t1 in planned {
                        out.push(fit_once(seg, t0, t1, f, half).0);
                        t0 = t1;
                    }
                    ends.clone_from(planned);
                }
                None => fit(seg, 0.0, 1.0, f, half, 0, &mut out, &mut ends),
            }
            if ctx.compat {
                ctx.record.fits.insert(key, ends);
            }
            out
        }
    }
}

/// Fit one cubic to the offset of `seg` over `[t0, t1]`, keeping the true
/// end points and end directions and choosing handle lengths by least
/// squares; halve the range until it is within [`TOLERANCE`]. `ends` gets each
/// piece's end parameter.
#[allow(clippy::too_many_arguments)]
fn fit(
    seg: &Seg,
    t0: f64,
    t1: f64,
    f: f64,
    half: V,
    depth: u32,
    out: &mut Vec<Seg>,
    ends: &mut Vec<f64>,
) {
    let (fitted, error) = fit_once(seg, t0, t1, f, half);
    if error <= TOLERANCE || depth >= MAX_DEPTH {
        out.push(fitted);
        ends.push(t1);
    } else {
        let mid = (t0 + t1) / 2.0;
        fit(seg, t0, mid, f, half, depth + 1, out, ends);
        fit(seg, mid, t1, f, half, depth + 1, out, ends);
    }
}

/// One cubic fitted to the offset of `seg` over `[t0, t1]`, and how far it
/// strays from the true offset.
fn fit_once(seg: &Seg, t0: f64, t1: f64, f: f64, half: V) -> (Seg, f64) {
    let p0 = offset_at(seg, t0, f, half);
    let p3 = offset_at(seg, t1, f, half);
    let u0 = offset_dir(seg, t0, f, half);
    let u1 = offset_dir(seg, t1, f, half);
    let target = |tau: f64| offset_at(seg, t0 + (t1 - t0) * tau, f, half);

    // C(τ) = (B0+B1)·p0 + (B2+B3)·p3 + a·B1·u0 − b·B2·u1, linear in a and b.
    let (mut aa, mut ab, mut bb, mut ar, mut br) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for k in 1..6 {
        let tau = k as f64 / 6.0;
        let u = 1.0 - tau;
        let (b0, b1, b2, b3) = (
            u * u * u,
            3.0 * u * u * tau,
            3.0 * u * tau * tau,
            tau * tau * tau,
        );
        let base = add(scale(p0, b0 + b1), scale(p3, b2 + b3));
        let r = sub(target(tau), base);
        let va = scale(u0, b1);
        let vb = scale(u1, -b2);
        aa += dot(va, va);
        ab += dot(va, vb);
        bb += dot(vb, vb);
        ar += dot(va, r);
        br += dot(vb, r);
    }
    let det = aa * bb - ab * ab;
    let chord = dist(p0, p3) / 3.0;
    let (mut a, mut b) = if det.abs() > 1e-9 {
        ((ar * bb - br * ab) / det, (aa * br - ab * ar) / det)
    } else {
        (chord, chord)
    };
    if !(a.is_finite() && b.is_finite()) || a < 0.0 || b < 0.0 {
        a = chord;
        b = chord;
    }
    let fitted = Seg::Cubic(p0, add(p0, scale(u0, a)), sub(p3, scale(u1, b)), p3);

    let error = (1..10)
        .map(|k| {
            let tau = k as f64 / 10.0;
            nearest_distance(&fitted, target(tau), tau)
        })
        .fold(0.0, f64::max);
    (fitted, error)
}

/// The distance from `p` to the nearest point of `seg`, searched around the
/// parameter `guess`: a coarse look within ±0.2 of it, then Newton's method
/// on the squared distance.
fn nearest_distance(seg: &Seg, p: V, guess: f64) -> f64 {
    let sq = |t: f64| {
        let r = sub(seg.at(t), p);
        dot(r, r)
    };
    let mut best = (guess, sq(guess));
    for k in 0..=8 {
        let t = (guess - 0.2 + 0.05 * k as f64).clamp(0.0, 1.0);
        let d = sq(t);
        if d < best.1 {
            best = (t, d);
        }
    }
    let mut t = best.0;
    for _ in 0..5 {
        let r = sub(seg.at(t), p);
        let d1 = seg.deriv(t);
        let slope = dot(r, d1);
        let curvature = dot(d1, d1) + dot(r, seg.deriv2(t));
        if curvature.abs() < 1e-12 {
            break;
        }
        let next = (t - slope / curvature).clamp(0.0, 1.0);
        if (next - t).abs() < 1e-9 {
            t = next;
            break;
        }
        t = next;
    }
    sq(t).min(best.1).sqrt()
}

/// The cap from side point `a` to side point `b` round the path's end `end`,
/// whose outward direction is `out`.
fn cap(kind: i64, a: V, b: V, end: V, out: V) -> Vec<Seg> {
    let r = dist(a, b) / 2.0;
    match kind {
        1 | 2 => {
            let c = lerp(a, b, 0.5);
            let u = norm(sub(a, c));
            let mut m = rot90ccw(u);
            if dot(m, out) < 0.0 {
                m = scale(m, -1.0);
            }
            let apex = add(c, scale(m, r));
            let k = KAPPA * r;
            vec![
                Seg::Cubic(a, add(a, scale(m, k)), add(apex, scale(u, k)), apex),
                Seg::Cubic(apex, sub(apex, scale(u, k)), add(b, scale(m, k)), b),
            ]
        }
        3 => {
            let ext = scale(out, r);
            vec![
                Seg::Line(a, add(a, ext)),
                Seg::Line(add(a, ext), add(b, ext)),
                Seg::Line(add(b, ext), b),
            ]
        }
        4 => {
            // Cut through the node along whichever axis is nearer the butt
            // cut; a 45° stroke is cut horizontally.
            let butt = sub(b, a);
            let axis = if butt.0.abs() >= butt.1.abs() - 1e-6 {
                (1.0, 0.0)
            } else {
                (0.0, 1.0)
            };
            let on_cut = |p: V| line_intersection(p, add(p, out), end, add(end, axis)).unwrap_or(p);
            let (a2, b2) = (on_cut(a), on_cut(b));
            vec![Seg::Line(a, a2), Seg::Line(a2, b2), Seg::Line(b2, b)]
        }
        _ => vec![Seg::Line(a, b)],
    }
}

/// Shorten the path by `d` along its length from the start. In compatible
/// mode a segment the trim takes whole shrinks to where the path now starts,
/// and stays.
fn trim_front(segs: &mut Vec<Seg>, d: f64, compat: bool) {
    let mut d = d;
    let mut i = 0;
    while d > 0.0 && i < segs.len() {
        let l = segs[i].length();
        if l <= d && i + 1 < segs.len() {
            d -= l;
            if compat {
                i += 1;
            } else {
                segs.remove(0);
            }
            continue;
        }
        let t = segs[i].t_at_length(d.min(l));
        segs[i] = segs[i].split(t).1;
        break;
    }
    if let Some(at) = segs.get(i).map(Seg::start) {
        for s in &mut segs[..i] {
            *s = s.collapsed(at);
        }
    }
}

/// Drop zero-length lines and merge a line into the next when the two run
/// along one line (a mitred straight corner, or a cap cut back along a side).
fn tidy(contour: Vec<Seg>) -> Vec<Seg> {
    let mut out: Vec<Seg> = Vec::with_capacity(contour.len());
    for seg in contour {
        if let Seg::Line(a, b) = seg {
            if dist(a, b) < 1e-6 {
                continue;
            }
            if let Some(last) = out.last_mut() {
                if let Seg::Line(p, q) = *last {
                    if dist(p, b) > 1e-6 && distance_to_line(q, p, b) < 0.01 {
                        *last = Seg::Line(p, b);
                        continue;
                    }
                }
            }
        }
        out.push(seg);
    }
    out
}

/// [`tidy`] for a closed contour: also merge across the joint where its last
/// segment meets its first.
fn tidy_closed(contour: Vec<Seg>) -> Vec<Seg> {
    let mut out = tidy(contour);
    while out.len() > 2 {
        let (Some(&Seg::Line(p, q)), Some(&Seg::Line(_, r))) = (out.last(), out.first()) else {
            break;
        };
        if dist(p, r) < 1e-6 || distance_to_line(q, p, r) >= 0.01 {
            break;
        }
        out.pop();
        out[0] = Seg::Line(p, r);
    }
    out
}

fn distance_to_line(p: V, a: V, b: V) -> f64 {
    let d = sub(b, a);
    let l = len(d);
    if l == 0.0 {
        return dist(p, a);
    }
    ((p.0 - a.0) * d.1 - (p.1 - a.1) * d.0).abs() / l
}

/// The signed area of a closed run of segments (positive counter-clockwise),
/// from its end points and handles — exact enough to tell orientation and
/// which ring is outer.
fn area(contour: &[Seg]) -> f64 {
    let mut pts = Vec::new();
    for seg in contour {
        for k in 0..8 {
            pts.push(seg.at(k as f64 / 8.0));
        }
    }
    let n = pts.len();
    (0..n)
        .map(|i| {
            let (a, b) = (pts[i], pts[(i + 1) % n]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum::<f64>()
        / 2.0
}

#[cfg(test)]
#[path = "stroker_tests.rs"]
mod tests;
