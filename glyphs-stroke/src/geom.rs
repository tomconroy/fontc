//! Plain 2-D vector and cubic-Bézier arithmetic.

pub(crate) type V = (f64, f64);

pub(crate) fn sub(a: V, b: V) -> V {
    (a.0 - b.0, a.1 - b.1)
}
pub(crate) fn add(a: V, b: V) -> V {
    (a.0 + b.0, a.1 + b.1)
}
pub(crate) fn scale(a: V, s: f64) -> V {
    (a.0 * s, a.1 * s)
}
pub(crate) fn len(a: V) -> f64 {
    a.0.hypot(a.1)
}
pub(crate) fn norm(a: V) -> V {
    let l = len(a);
    if l == 0.0 {
        (0.0, 0.0)
    } else {
        (a.0 / l, a.1 / l)
    }
}
pub(crate) fn rot90ccw(a: V) -> V {
    (-a.1, a.0)
}
pub(crate) fn dist(a: V, b: V) -> f64 {
    len(sub(a, b))
}
pub(crate) fn lerp(a: V, b: V, t: f64) -> V {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}
pub(crate) fn dot(a: V, b: V) -> f64 {
    a.0 * b.0 + a.1 * b.1
}

/// The intersection of infinite lines `a1→a2` and `b1→b2`; `None` when nearly
/// parallel.
pub(crate) fn line_intersection(a1: V, a2: V, b1: V, b2: V) -> Option<V> {
    let d1 = sub(a2, a1);
    let d2 = sub(b2, b1);
    let denom = d1.0 * d2.1 - d1.1 * d2.0;
    if denom.abs() < 1e-9 * (len(d1) * len(d2)).max(1.0) {
        return None;
    }
    let t = ((b1.0 - a1.0) * d2.1 - (b1.1 - a1.1) * d2.0) / denom;
    Some(add(a1, scale(d1, t)))
}

/// De Casteljau split of a cubic at `t`: returns the two halves' control
/// points `([p0,c1,c2,m], [m,d1,d2,p3])`.
pub(crate) fn split_cubic(p0: V, c1: V, c2: V, p3: V, t: f64) -> ([V; 4], [V; 4]) {
    let a = lerp(p0, c1, t);
    let b = lerp(c1, c2, t);
    let c = lerp(c2, p3, t);
    let d = lerp(a, b, t);
    let e = lerp(b, c, t);
    let m = lerp(d, e, t);
    ([p0, a, d, m], [m, e, c, p3])
}
