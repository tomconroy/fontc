use super::*;
use crate::{expand_compatible, StrokedPath};

use NodeKind::{Curve as C, Line as L, OffCurve as O};

fn n(x: f64, y: f64, kind: NodeKind) -> Node {
    Node::new(x, y, kind)
}

fn round_stroke(width: f64) -> Stroke {
    Stroke {
        width,
        height: width,
        cap_start: 1,
        cap_end: 1,
        position: 0.0,
        fill: false,
    }
}

/// Points along a run of segments.
fn sample(segs: &[Seg]) -> Vec<V> {
    segs.iter()
        .filter(|s| !s.is_degenerate())
        .flat_map(|s| (0..=64).map(move |k| s.at(k as f64 / 64.0)))
        .collect()
}

fn distance_to_segment(p: V, a: V, b: V) -> f64 {
    let d = sub(b, a);
    let l2 = dot(d, d);
    let t = if l2 == 0.0 {
        0.0
    } else {
        (dot(sub(p, a), d) / l2).clamp(0.0, 1.0)
    };
    dist(p, add(a, scale(d, t)))
}

fn distance_to_polyline(p: V, line: &[V]) -> f64 {
    line.windows(2)
        .map(|w| distance_to_segment(p, w[0], w[1]))
        .fold(f64::MAX, f64::min)
}

/// With equal thicknesses and round caps, every point of a stroke's outline
/// lies half a thickness from the centerline. A loop left on the inside of a
/// tight turn does not: it doubles back inside the stroke. Where the
/// centerline crosses itself (`crossings`) the outline runs through the other
/// branch's stroke, so those neighbourhoods are skipped.
fn assert_on_the_envelope(
    nodes: &[Node],
    closed: bool,
    width: f64,
    outline: &[Contour],
    contours: usize,
    crossings: &[V],
) {
    let r = width / 2.0;
    let line = sample(&segments(nodes, closed, None));
    assert_eq!(outline.len(), contours);
    for contour in outline {
        for p in sample(contour) {
            if crossings.iter().any(|c| dist(p, *c) < width * 1.5) {
                continue;
            }
            let d = distance_to_polyline(p, &line);
            assert!(
                (d - r).abs() < 1.0,
                "{p:?} lies {d:.1} from the centerline, not {r}"
            );
        }
    }
}

fn figure_8() -> Vec<Node> {
    vec![
        n(700.0, 600.0, O),
        n(800.0, 700.0, O),
        n(800.0, 800.0, C),
        n(800.0, 950.0, O),
        n(200.0, 950.0, O),
        n(200.0, 800.0, C),
        n(200.0, 700.0, O),
        n(300.0, 600.0, O),
        n(500.0, 500.0, C),
        n(700.0, 400.0, O),
        n(800.0, 300.0, O),
        n(800.0, 200.0, C),
        n(800.0, 50.0, O),
        n(200.0, 50.0, O),
        n(200.0, 200.0, C),
        n(200.0, 300.0, O),
        n(300.0, 400.0, O),
        n(500.0, 500.0, C),
    ]
}

/// A bracket: a corner rounded tighter (radius 24) than the stroke is thick.
fn bracket() -> Vec<Node> {
    vec![
        n(1000.0, -400.0, L),
        n(450.0, -400.0, L),
        n(434.0, -400.0, O),
        n(426.0, -392.0, O),
        n(426.0, -376.0, C),
        n(426.0, 600.0, L),
    ]
}

/// A hook that turns back on itself within a few units, between two strokes.
fn hook() -> Vec<Node> {
    vec![
        n(600.0, 880.0, L),
        n(550.0, 840.0, O),
        n(490.0, 820.0, O),
        n(430.0, 820.0, C),
        n(360.0, 820.0, O),
        n(300.0, 840.0, O),
        n(258.0, 880.0, C),
        n(250.0, 888.0, O),
        n(248.0, 886.0, O),
        n(255.0, 877.0, C),
        n(320.0, 790.0, O),
        n(350.0, 680.0, O),
        n(350.0, 560.0, C),
    ]
}

/// An S whose stroke is much taller than wide, so its offsets curve hard.
fn s_curve() -> Vec<Node> {
    vec![
        n(100.0, 100.0, L),
        n(400.0, 0.0, O),
        n(500.0, 300.0, O),
        n(300.0, 400.0, C),
        n(100.0, 500.0, O),
        n(200.0, 800.0, O),
        n(500.0, 700.0, C),
    ]
}

#[test]
fn a_figure_8_keeps_to_the_envelope() {
    let path = figure_8();
    let outline = expand(&path, true, &round_stroke(100.0));
    assert_on_the_envelope(&path, true, 100.0, &outline, 2, &[(500.0, 500.0)]);
}

#[test]
fn a_corner_rounded_tighter_than_the_stroke_leaves_no_loop() {
    let path = bracket();
    let outline = expand(&path, false, &round_stroke(144.0));
    assert_on_the_envelope(&path, false, 144.0, &outline, 1, &[]);
}

#[test]
fn a_hook_that_turns_back_on_itself_leaves_no_loop() {
    let path = hook();
    let outline = expand(&path, false, &round_stroke(144.0));
    assert_on_the_envelope(&path, false, 144.0, &outline, 1, &[]);
}

/// The kinds of each contour's segments: what two masters must share.
fn shape(outline: &[Contour]) -> Vec<Vec<bool>> {
    outline
        .iter()
        .map(|c| c.iter().map(|s| matches!(s, Seg::Cubic(..))).collect())
        .collect()
}

/// Each contour is closed, every segment starting where the last ended.
fn assert_closed(outline: &[Contour]) {
    for contour in outline {
        let mut prev = contour.last().unwrap().end();
        for seg in contour {
            assert!(dist(prev, seg.start()) < 1e-6, "{prev:?} {:?}", seg.start());
            prev = seg.end();
        }
    }
}

/// How far apart two outlines are drawn, both ways round.
fn drawn_apart(a: &[Contour], b: &[Contour]) -> f64 {
    let (pa, pb): (Vec<Vec<V>>, Vec<Vec<V>>) = (
        a.iter().map(|c| sample(c)).collect(),
        b.iter().map(|c| sample(c)).collect(),
    );
    let one_way = |from: &[Vec<V>], to: &[Vec<V>]| {
        from.iter()
            .flatten()
            .map(|p| {
                to.iter()
                    .map(|line| distance_to_polyline(*p, line))
                    .fold(f64::MAX, f64::min)
            })
            .fold(0.0, f64::max)
    };
    one_way(&pa, &pb).max(one_way(&pb, &pa))
}

fn masters<'a>(nodes: &'a [Vec<Node>], closed: bool, strokes: &[Stroke]) -> Vec<StrokedPath<'a>> {
    nodes
        .iter()
        .zip(strokes)
        .map(|(nodes, stroke)| StrokedPath {
            nodes,
            closed,
            stroke: *stroke,
        })
        .collect()
}

/// Expand compatibly, check the masters match and each draws what it draws
/// alone (where, alone, they don't match); returns the outlines.
fn compatible(nodes: &[Vec<Node>], closed: bool, strokes: &[Stroke]) -> Vec<Vec<Contour>> {
    let alone: Vec<Vec<Contour>> = nodes
        .iter()
        .zip(strokes)
        .map(|(nodes, stroke)| expand(nodes, closed, stroke))
        .collect();
    assert!(
        alone.iter().any(|a| shape(a) != shape(&alone[0])),
        "alone, the masters already match"
    );
    let together = expand_compatible(&masters(nodes, closed, strokes)).unwrap();
    for (master, (a, t)) in alone.iter().zip(&together).enumerate() {
        assert_closed(t);
        assert_eq!(shape(t), shape(&together[0]), "master {master}");
        let apart = drawn_apart(a, t);
        assert!(
            apart < 1.0,
            "master {master} is drawn {apart:.2} from its own expansion"
        );
    }
    together
}

#[test]
fn masters_of_different_thickness_fit_alike() {
    let path = s_curve();
    let strokes = [
        Stroke {
            width: 20.0,
            height: 60.0,
            ..round_stroke(20.0)
        },
        Stroke {
            width: 60.0,
            height: 300.0,
            ..round_stroke(60.0)
        },
    ];
    compatible(&[path.clone(), path], false, &strokes);
}

#[test]
fn masters_that_move_their_nodes_fit_alike() {
    let thin = s_curve();
    let wide: Vec<Node> = thin
        .iter()
        .map(|p| Node::new(p.x * 1.6, p.y * 0.8, p.kind))
        .collect();
    let stroke = Stroke {
        height: 120.0,
        ..round_stroke(40.0)
    };
    compatible(&[thin, wide], false, &[stroke, stroke]);
}

#[test]
fn a_loop_in_one_master_only_collapses_in_the_other() {
    let path = hook();
    let strokes = [round_stroke(20.0), round_stroke(144.0)];
    let outlines = compatible(&[path.clone(), path.clone()], false, &strokes);
    for (outline, stroke) in outlines.iter().zip(&strokes) {
        assert_on_the_envelope(&path, false, stroke.width, outline, 1, &[]);
    }
}

#[test]
fn an_inside_corner_cut_in_one_master_is_mitred_in_another() {
    // a thin stroke turns the corner's inside with a miter, a thick one cuts
    // it where the two offsets cross
    let path = bracket();
    let strokes = [round_stroke(10.0), round_stroke(144.0)];
    let outlines = compatible(&[path.clone(), path.clone()], false, &strokes);
    for (outline, stroke) in outlines.iter().zip(&strokes) {
        assert_on_the_envelope(&path, false, stroke.width, outline, 1, &[]);
    }
}

#[test]
fn a_round_inset_cap_that_eats_a_segment_in_one_master() {
    // the first segment is 30 long: a 144 stroke's inset cap trims 64.8,
    // past it; a 20 stroke's trims 9
    let path = vec![
        n(0.0, 0.0, L),
        n(30.0, 0.0, L),
        n(30.0, 100.0, O),
        n(130.0, 200.0, O),
        n(300.0, 200.0, C),
    ];
    let strokes = [
        Stroke {
            cap_start: 2,
            cap_end: 2,
            ..round_stroke(20.0)
        },
        Stroke {
            cap_start: 2,
            cap_end: 2,
            ..round_stroke(144.0)
        },
    ];
    compatible(&[path.clone(), path], false, &strokes);
}

#[test]
fn rings_fit_alike() {
    let path = figure_8();
    let strokes = [round_stroke(30.0), round_stroke(120.0)];
    let outlines = compatible(&[path.clone(), path], true, &strokes);
    assert_eq!(outlines[0].len(), 2);
}

#[test]
fn one_master_expands_as_alone() {
    let path = hook();
    let stroke = round_stroke(144.0);
    assert_eq!(
        expand_compatible(&masters(std::slice::from_ref(&path), false, &[stroke])).unwrap(),
        vec![expand(&path, false, &stroke)]
    );
}

#[test]
fn masters_whose_caps_differ_are_refused() {
    let path = hook();
    let strokes = [
        round_stroke(20.0),
        Stroke {
            cap_end: 3,
            ..round_stroke(20.0)
        },
    ];
    assert_eq!(
        expand_compatible(&masters(&[path.clone(), path], false, &strokes)),
        Err(Incompatible::Stroke("end caps"))
    );
}

#[test]
fn masters_whose_nodes_differ_are_refused() {
    let strokes = [round_stroke(20.0), round_stroke(20.0)];
    assert_eq!(
        expand_compatible(&masters(&[hook(), bracket()], false, &strokes)),
        Err(Incompatible::Paths)
    );
}

#[test]
fn unsupported_strokes_say_why() {
    assert_eq!(round_stroke(20.0).unsupported(), None);
    assert_eq!(
        Stroke {
            cap_end: 7,
            ..round_stroke(20.0)
        }
        .unsupported()
        .as_deref(),
        Some("line cap 7 at its end (Glyphs has 0 to 4)")
    );
    assert!(round_stroke(0.0).unsupported().is_some());
}

/// Halfway between two masters' outlines, segment by segment.
fn halfway(a: &[Contour], b: &[Contour]) -> Vec<Contour> {
    let mid = |p: V, q: V| lerp(p, q, 0.5);
    a.iter()
        .zip(b)
        .map(|(ca, cb)| {
            ca.iter()
                .zip(cb)
                .map(|(sa, sb)| match (*sa, *sb) {
                    (Seg::Line(a0, a1), Seg::Line(b0, b1)) => Seg::Line(mid(a0, b0), mid(a1, b1)),
                    (Seg::Cubic(a0, a1, a2, a3), Seg::Cubic(b0, b1, b2, b3)) => {
                        Seg::Cubic(mid(a0, b0), mid(a1, b1), mid(a2, b2), mid(a3, b3))
                    }
                    _ => panic!("incompatible"),
                })
                .collect()
        })
        .collect()
}

/// The intervals of row `y` that `contours` fill, by the non-zero rule.
fn row_fill(contours: &[Vec<V>], y: f64) -> Vec<(f64, f64)> {
    let mut crossings: Vec<(f64, i32)> = Vec::new();
    for line in contours {
        for k in 0..line.len() {
            let (a, b) = (line[k], line[(k + 1) % line.len()]);
            if (a.1 <= y) != (b.1 <= y) {
                let x = a.0 + (y - a.1) / (b.1 - a.1) * (b.0 - a.0);
                crossings.push((x, if b.1 > a.1 { 1 } else { -1 }));
            }
        }
    }
    crossings.sort_by(|p, q| p.0.total_cmp(&q.0));
    let (mut winding, mut out, mut from) = (0, Vec::new(), 0.0);
    for (x, w) in crossings {
        let was = winding != 0;
        winding += w;
        match (was, winding != 0) {
            (false, true) => from = x,
            (true, false) => out.push((from, x)),
            _ => (),
        }
    }
    out
}

fn covered(intervals: &[(f64, f64)]) -> f64 {
    intervals.iter().map(|(a, b)| b - a).sum()
}

fn intersection(a: &[(f64, f64)], b: &[(f64, f64)]) -> f64 {
    a.iter()
        .flat_map(|x| {
            b.iter()
                .map(move |y| (x.1.min(y.1) - x.0.max(y.0)).max(0.0))
        })
        .sum()
}

/// How much of the fill two outlines don't share, as a share of the second's
/// ink, by rows half a unit apart.
fn fill_difference(a: &[Contour], b: &[Contour]) -> f64 {
    let flat = |o: &[Contour]| o.iter().map(|c| sample(c)).collect::<Vec<_>>();
    let (fa, fb) = (flat(a), flat(b));
    let ys = fa.iter().chain(&fb).flatten().map(|p| p.1);
    let (lo, hi) = ys.fold((f64::MAX, f64::MIN), |(lo, hi), y| (lo.min(y), hi.max(y)));
    let (mut xor, mut ink) = (0.0, 0.0);
    let mut y = lo + 0.25;
    while y < hi {
        let (ra, rb) = (row_fill(&fa, y), row_fill(&fb, y));
        let both = intersection(&ra, &rb);
        xor += covered(&ra) + covered(&rb) - 2.0 * both;
        ink += covered(&rb);
        y += 0.5;
    }
    xor / ink
}

/// Between masters a variable font interpolates their outlines, where Glyphs
/// expands the interpolated centerline. Halfway, the two fill the same to
/// within a fraction of a percent; where a corner or loop is cut in one
/// master and not the other the outlines part further, though inside the ink.
#[test]
fn halfway_between_masters_fills_as_the_halfway_stroke() {
    let cases: Vec<(&str, Vec<Node>, bool, [Stroke; 2])> = vec![
        (
            "s curve",
            s_curve(),
            false,
            [
                Stroke {
                    width: 20.0,
                    height: 60.0,
                    ..round_stroke(20.0)
                },
                Stroke {
                    width: 60.0,
                    height: 300.0,
                    ..round_stroke(60.0)
                },
            ],
        ),
        (
            "figure 8",
            figure_8(),
            true,
            [round_stroke(30.0), round_stroke(120.0)],
        ),
        (
            "bracket",
            bracket(),
            false,
            [round_stroke(10.0), round_stroke(144.0)],
        ),
        (
            "hook",
            hook(),
            false,
            [round_stroke(20.0), round_stroke(144.0)],
        ),
    ];
    for (name, path, closed, strokes) in cases {
        let outlines = compatible(&[path.clone(), path.clone()], closed, &strokes);
        let between = halfway(&outlines[0], &outlines[1]);
        let mid = Stroke {
            width: (strokes[0].width + strokes[1].width) / 2.0,
            height: (strokes[0].height + strokes[1].height) / 2.0,
            ..strokes[0]
        };
        let expanded = expand(&path, closed, &mid);
        let apart = drawn_apart(&between, &expanded);
        let differ = fill_difference(&between, &expanded);
        assert!(
            differ < 0.01,
            "{name}: fills differ by {:.2}% (outlines {apart:.2} apart)",
            differ * 100.0
        );
    }
}

/// A circle of radius 300 about (500, 500), counter-clockwise from its right.
fn circle() -> Vec<Node> {
    let k = 300.0 * 0.5523;
    vec![
        n(800.0, 500.0 + k, O),
        n(500.0 + k, 800.0, O),
        n(500.0, 800.0, C),
        n(500.0 - k, 800.0, O),
        n(200.0, 500.0 + k, O),
        n(200.0, 500.0, C),
        n(200.0, 500.0 - k, O),
        n(500.0 - k, 200.0, O),
        n(500.0, 200.0, C),
        n(500.0 + k, 200.0, O),
        n(800.0, 500.0 - k, O),
        n(800.0, 500.0, C),
    ]
}

/// The same circle, clockwise: every curve's nodes in the opposite order.
fn circle_clockwise() -> Vec<Node> {
    let mut nodes = circle();
    nodes.reverse();
    // a closed path's start node is its last; after reversing, the off-curve
    // pairs must each precede their on-curve again
    nodes.rotate_left(1);
    nodes
}

/// A filled stroke keeps its right side, whichever way the path runs: on a
/// path stroked to its left (`strokePos` 1) that is the path itself, the
/// stroke on the outside of a clockwise path dropped (Glyphs 3.5 exports a
/// fisheye drawn so as a dot inside its ring). Always one counter-clockwise
/// contour.
#[test]
fn a_filled_stroke_keeps_its_right_side() {
    let stroke = Stroke {
        position: 1.0,
        fill: true,
        ..round_stroke(152.0)
    };
    for (name, path) in [("ccw", circle()), ("cw", circle_clockwise())] {
        let out = expand(&path, true, &stroke);
        assert_eq!(out.len(), 1, "{name}");
        let drawn = sample(&out[0]);
        assert!(area(&out[0]) > 0.0, "{name} runs clockwise");
        for p in &drawn {
            let r = dist(*p, (500.0, 500.0));
            assert!(
                (r - 300.0).abs() < 1.0,
                "{name}: {p:?} is {r:.1} from the center"
            );
        }
    }
    // a centered filled stroke on a counter-clockwise path: its outer edge
    let out = expand(
        &circle(),
        true,
        &Stroke {
            fill: true,
            ..round_stroke(152.0)
        },
    );
    let r = dist(sample(&out[0])[0], (500.0, 500.0));
    assert!((r - 376.0).abs() < 1.0, "{r:.1}");
}
