//! Finding which photos overlap and which keypoints correspond.
//!
//! Only a few hundred coarse keypoints per photo are compared exhaustively.
//! They give the epipolar geometry and a rough ground homography, which predict
//! where every other keypoint must land, so the full set is matched by looking
//! at a handful of neighbours instead of thousands.
use crate::{
    features::{dot, Desc, Features, DESC_NORM},
    geometry::*,
};
use rayon::prelude::*;

pub struct View<'a> {
    pub f: &'a Features,
    pub lens: Lens,
    /// Normalised (distorted) image coordinates.
    pub n: Vec<V2>,
    /// Undistorted image-plane coordinates.
    pub u: Vec<V2>,
    grid: Grid,
}

struct Grid {
    nx: usize,
    ny: usize,
    start: Vec<u32>,
    items: Vec<u32>,
}

const CELL: f64 = 1.0 / 48.0;

impl Grid {
    fn new(p: &[V2]) -> Self {
        let (nx, ny) = (49, 49);
        let cell = |v: &V2| Self::at(v.x).min(nx - 1) + nx * Self::at(v.y).min(ny - 1);
        let mut start = vec![0u32; nx * ny + 1];
        for v in p {
            start[cell(v) + 1] += 1;
        }
        for i in 0..nx * ny {
            start[i + 1] += start[i];
        }
        let mut fill = start.clone();
        let mut items = vec![0u32; p.len()];
        for (i, v) in p.iter().enumerate() {
            let c = cell(v);
            items[fill[c] as usize] = i as u32;
            fill[c] += 1;
        }
        Self { nx, ny, start, items }
    }
    fn at(v: f64) -> usize {
        ((v + 0.5) / CELL).max(0.0) as usize
    }
    fn cell(&self, x: i64, y: i64) -> &[u32] {
        if x < 0 || y < 0 || x >= self.nx as i64 || y >= self.ny as i64 {
            return &[];
        }
        let i = y as usize * self.nx + x as usize;
        &self.items[self.start[i] as usize..self.start[i + 1] as usize]
    }
}

impl<'a> View<'a> {
    pub fn new(f: &'a Features, lens: Lens) -> Self {
        let n: Vec<V2> = f.kps.iter().map(|k| lens.to_norm(k.x as f64, k.y as f64)).collect();
        let u = n.iter().map(|p| lens.undistort(*p)).collect();
        Self { f, lens, grid: Grid::new(&n), n, u }
    }
    pub fn relens(&mut self, lens: Lens) {
        self.lens = lens;
        self.u = self.n.iter().map(|p| lens.undistort(*p)).collect();
    }
}

#[derive(Clone, Debug)]
pub struct Pair {
    pub a: usize,
    pub b: usize,
    pub rel: Relative,
    /// Verified (keypoint in a, keypoint in b).
    pub m: Vec<(u32, u32)>,
}

#[inline]
fn dist2(s: u32) -> f32 {
    (2.0 - 2.0 * s as f32 / DESC_NORM).max(0.0)
}

/// Mutual best matches among the `top` coarsest keypoints.
pub fn coarse(a: &[Desc], b: &[Desc], top: usize, ratio: f32) -> Vec<(u32, u32)> {
    let (a, b) = (&a[..a.len().min(top)], &b[..b.len().min(top)]);
    let mut best_b = vec![(0u32, u32::MAX); b.len()];
    let mut best_a = vec![(0u32, 0u32, u32::MAX); a.len()];
    for (i, x) in a.iter().enumerate() {
        let e = &mut best_a[i];
        for (j, y) in b.iter().enumerate() {
            let s = dot(x, y);
            if s > e.0 {
                *e = (s, e.0, j as u32);
            } else if s > e.1 {
                e.1 = s;
            }
            if s > best_b[j].0 {
                best_b[j] = (s, i as u32);
            }
        }
    }
    best_a
        .iter()
        .enumerate()
        .filter(|(i, e)| e.2 != u32::MAX && best_b[e.2 as usize].1 == *i as u32 && dist2(e.0) < ratio * ratio * dist2(e.1))
        .map(|(i, e)| (i as u32, e.2))
        .collect()
}

/// Keeps matches that agree on how much one photo is turned and scaled against
/// the other. Overlapping aerial photos differ by nearly the same turn
/// everywhere, while wrong matches are spread evenly, so this removes most of
/// them before any geometry is estimated.
pub fn coherent(a: &Features, b: &Features, m: &[(u32, u32)]) -> Vec<(u32, u32)> {
    use std::f32::consts::{PI, TAU};
    if m.len() < 6 {
        return vec![];
    }
    let turn: Vec<(f32, f32)> = m
        .iter()
        .map(|x| {
            let (p, q) = (&a.kps[x.0 as usize], &b.kps[x.1 as usize]);
            ((q.angle - p.angle).rem_euclid(TAU), (q.scale / p.scale).ln())
        })
        .collect();
    let near = |t: &(f32, f32), c: &(f32, f32)| -> f32 {
        let d = (t.0 - c.0 + PI).rem_euclid(TAU) - PI;
        (1.0 - (d / 0.45).powi(2) - ((t.1 - c.1) / 0.55).powi(2)).max(0.0)
    };
    let c = turn.iter().max_by(|x, y| {
        let s = |c: &(f32, f32)| turn.iter().map(|t| near(t, c)).sum::<f32>();
        s(x).total_cmp(&s(y))
    });
    let c = *c.unwrap();
    m.iter().zip(&turn).filter(|(_, t)| near(t, &c) > 0.0).map(|(m, _)| *m).collect()
}

/// Verified matches of all candidate pairs, looking harder around photos that
/// connect to few others.
pub fn match_all(views: &[View], cand: &[Candidate], quick: &[Vec<(u32, u32)>]) -> Vec<Pair> {
    const GOOD: usize = 120;
    let id = |c: &Candidate| (c.0 as u64) << 32 | c.1 as u64 | 1 << 62;
    let mut found: Vec<Option<Pair>> = cand
        .par_iter()
        .zip(quick)
        .map(|(c, q)| expand(&views[c.0], &views[c.1], q, id(c)).map(|(rel, m)| Pair { a: c.0, b: c.1, rel, m }))
        .collect();
    let mut links = vec![0; views.len()];
    for p in found.iter().flatten().filter(|p| p.m.len() >= GOOD) {
        links[p.a] += 1;
        links[p.b] += 1;
    }
    found.par_iter_mut().zip(cand).for_each(|(p, c)| {
        let have = p.as_ref().map_or(0, |p| p.m.len());
        if !c.2 || have >= GOOD || links[c.0].min(links[c.1]) >= 5 {
            return;
        }
        let (va, vb) = (&views[c.0], &views[c.1]);
        let m = coherent(va.f, vb.f, &coarse(&va.f.desc, &vb.f.desc, 3500, 0.88));
        if let Some((rel, m)) = expand(va, vb, &m, id(c) ^ 0x77).filter(|r| r.1.len() > have) {
            *p = Some(Pair { a: c.0, b: c.1, rel, m });
        }
    });
    found.into_iter().flatten().filter(|p| p.m.len() >= 25).collect()
}

/// Two photos, and whether they are among each other's closest.
pub type Candidate = (usize, usize, bool);

/// Pairs worth matching. With positions these are near neighbours; without,
/// every pair is scored on a few features and the best per photo are kept.
pub fn candidates(pos: &[Option<V3>], feats: &[Features], k: usize) -> Vec<Candidate> {
    let n = pos.len();
    let known = pos.iter().filter(|p| p.is_some()).count();
    let mut near: Vec<Vec<usize>> = vec![vec![]; n];
    if known * 10 >= n * 9 && known > 2 {
        near = (0..n)
            .into_par_iter()
            .map(|i| {
                let Some(p) = pos[i] else { return vec![] };
                let mut d: Vec<(f64, usize)> = (0..n)
                    .filter(|&j| j != i)
                    .filter_map(|j| pos[j].map(|q| ((p - q).xy().norm_squared() + 0.25 * (p.z - q.z).powi(2), j)))
                    .collect();
                let m = k.min(d.len());
                if m > 0 && m < d.len() {
                    d.select_nth_unstable_by(m - 1, |a, b| a.0.total_cmp(&b.0));
                }
                d.truncate(m);
                d.sort_by(|a, b| a.0.total_cmp(&b.0));
                d[..m].iter().map(|x| x.1).collect()
            })
            .collect();
    }
    let lone: Vec<usize> = (0..n).filter(|&i| near[i].is_empty()).collect();
    if !lone.is_empty() {
        // In a small set every pair is worth a try, however weak the first look.
        let least = if n <= 2 * k { 0 } else { 6 };
        let scored: Vec<(usize, usize, usize)> = lone
            .par_iter()
            .flat_map_iter(|&i| (0..n).filter(move |&j| j != i && (j > i || pos[j].is_some())).map(move |j| (i, j)))
            .map(|(i, j)| (i, j, coarse(&feats[i].desc, &feats[j].desc, 250, 0.8).len()))
            .filter(|s| s.2 >= least)
            .collect();
        let mut by: Vec<Vec<(usize, usize)>> = vec![vec![]; n];
        for (i, j, s) in scored {
            by[i].push((s, j));
            by[j].push((s, i));
        }
        for &i in &lone {
            by[i].sort_by(|a, b| b.cmp(a));
            near[i] = by[i].iter().take(k).map(|x| x.1).collect();
        }
    }
    let mut out: Vec<Candidate> = near.iter().enumerate().flat_map(|(i, v)| v.iter().enumerate().map(move |(r, &j)| (i.min(j), i.max(j), r < 7))).collect();
    // Close pairs first, so that they survive the removal of repeats.
    out.sort_unstable_by_key(|c| (c.0, c.1, !c.2));
    out.dedup_by_key(|c| (c.0, c.1));
    out
}

/// Chooses the main radial distortion term by how well strong pairs agree with
/// a rigid scene. Wide lenses are otherwise too bent for the first estimates.
pub fn calibrate_radial(views: &[View], pairs: &[((usize, usize), &[(u32, u32)])], lens: Lens) -> f64 {
    let mut strong: Vec<_> = pairs.iter().filter(|p| p.1.len() >= 40).collect();
    strong.sort_by_key(|p| std::cmp::Reverse(p.1.len()));
    // Spread the sample over the flight rather than taking one spot.
    let take = strong.len().min(60);
    let sample: Vec<_> = strong[..take].iter().step_by(take.div_ceil(16).max(1)).collect();
    if sample.is_empty() {
        return lens.p[3];
    }
    let score = |k1: f64| -> f64 {
        let mut l = lens;
        l.p[3] = k1;
        sample
            .par_iter()
            .map(|((i, j), m)| {
                let a: Vec<V2> = m.iter().map(|x| l.undistort(views[*i].n[x.0 as usize])).collect();
                let b: Vec<V2> = m.iter().map(|x| l.undistort(views[*j].n[x.1 as usize])).collect();
                let Some(r) = relative_pose(&a, &b, 0.0012, 150, 7) else { return 0.0 };
                let e = skew(&r.t) * r.r;
                let t2 = 0.0012f64.powi(2);
                r.inliers.iter().map(|&q| 1.0 - sampson2(&e, &a[q], &b[q]) / t2).sum::<f64>() / a.len() as f64
            })
            .sum::<f64>()
            / sample.len() as f64
    };
    let grid: Vec<(f64, f64)> = [-0.32, -0.24, -0.16, -0.08, 0.0, 0.08].iter().map(|&k| (score(k), k)).collect();
    let zero = grid[4].0;
    let mut best = grid.iter().copied().fold((0.0, 0.0), |a, b| if b.0 > a.0 { b } else { a });
    for d in [-0.04, 0.04] {
        let k = best.1 + d;
        let s = score(k);
        if s > best.0 {
            best = (s, k);
        }
    }
    if best.0 > zero * 1.03 {
        best.1
    } else {
        lens.p[3]
    }
}

/// Verifies a pair and expands it to all keypoints.
pub fn expand(va: &View, vb: &View, seed: &[(u32, u32)], id: u64) -> Option<(Relative, Vec<(u32, u32)>)> {
    let split = |m: &[(u32, u32)]| -> (Vec<V2>, Vec<V2>) { m.iter().map(|x| (va.u[x.0 as usize], vb.u[x.1 as usize])).unzip() };
    let (a, b) = split(seed);
    let first = relative_pose(&a, &b, 0.002, 1000, id)?;
    if first.inliers.len() < 10 {
        return None;
    }
    let kept: Vec<(u32, u32)> = first.inliers.iter().map(|&i| seed[i]).collect();
    let (na, nb): (Vec<V2>, Vec<V2>) = kept.iter().map(|x| (va.n[x.0 as usize], vb.n[x.1 as usize])).unzip();
    let mut all = kept.clone();
    if let Some((h, _)) = ground_homography(&na, &nb, 0.03, id) {
        // Typical relief around the plane decides how far along the line to look.
        let mut dev: Vec<f64> = na.iter().zip(&nb).map(|(p, q)| (apply_h(&h, p) - q).norm()).collect();
        dev.sort_by(f64::total_cmp);
        let reach = (dev[dev.len() * 9 / 10] * 2.0 + 0.012).clamp(0.02, 0.12);
        let e = skew(&first.t) * first.r;
        all = guided(va, vb, &h, &e, reach);
        if all.len() < kept.len() {
            all = kept;
        }
    }
    let (a, b) = split(&all);
    let rel = relative_pose(&a, &b, 0.0012, 300, id ^ 0x55)?;
    let m: Vec<(u32, u32)> = rel.inliers.iter().map(|&i| all[i]).collect();
    // Keypoint directions were not used to find these, so they expose a wrong
    // solution: its matches point in all directions.
    let same = coherent(va.f, vb.f, &m);
    (same.len() * 10 >= m.len() * 6).then_some((rel, same))
}

fn guided(va: &View, vb: &View, h: &M3, e: &M3, reach: f64) -> Vec<(u32, u32)> {
    const BAND: f64 = 0.005;
    let mut best_b: Vec<(u32, u32)> = vec![(0, u32::MAX); vb.n.len()];
    let mut best_a: Vec<(u32, u32)> = Vec::with_capacity(va.n.len());
    let mut seen: Vec<u32> = vec![];
    for i in 0..va.n.len() {
        let mut top = (0u32, 0u32, u32::MAX);
        let p = apply_h(h, &va.n[i]);
        if p.x.abs() < 0.5 + reach && p.y.abs() < 0.5 + reach {
            let l = e * V3::new(va.u[i].x, va.u[i].y, 1.0);
            let ln = l.xy().norm().max(1e-12);
            // Walk the line direction in the distorted image, centred on the
            // plane prediction.
            let c = vb.lens.undistort(p);
            let off = (l.x * c.x + l.y * c.y + l.z) / ln;
            let foot = V2::new(c.x - off * l.x / ln, c.y - off * l.y / ln);
            let dir = V2::new(-l.y / ln, l.x / ln);
            if (off * vb.lens.p[0]).abs() < reach {
                seen.clear();
                let ext = reach / vb.lens.p[0];
                let steps = (reach / CELL).ceil() as i64;
                let mut last = (i64::MIN, i64::MIN);
                for s in -steps..=steps {
                    let q = foot + dir * (ext * s as f64 / steps as f64);
                    let d = vb.lens.distort(q.x, q.y);
                    let cell = (((d.x + 0.5) / CELL).floor() as i64, ((d.y + 0.5) / CELL).floor() as i64);
                    if cell == last {
                        continue;
                    }
                    last = cell;
                    for (dx, dy) in [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)] {
                        let c = (cell.0 + dx, cell.1 + dy);
                        let key = (c.1 * 64 + c.0) as u32;
                        if seen.contains(&key) {
                            continue;
                        }
                        seen.push(key);
                        for &j in vb.grid.cell(c.0, c.1) {
                            let u = vb.u[j as usize];
                            if ((l.x * u.x + l.y * u.y + l.z) / ln).abs() * vb.lens.p[0] > BAND {
                                continue;
                            }
                            let s = dot(&va.f.desc[i], &vb.f.desc[j as usize]);
                            if s > top.0 {
                                top = (s, top.0, j);
                            } else if s > top.1 {
                                top.1 = s;
                            }
                            if s > best_b[j as usize].0 {
                                best_b[j as usize] = (s, i as u32);
                            }
                        }
                    }
                }
            }
        }
        let ok = top.2 != u32::MAX && dist2(top.0) < 0.45 && dist2(top.0) < 0.72 * dist2(top.1);
        best_a.push(if ok { (top.0, top.2) } else { (0, u32::MAX) });
    }
    best_a
        .iter()
        .enumerate()
        .filter(|(i, x)| x.1 != u32::MAX && best_b[x.1 as usize].1 == *i as u32)
        .map(|(i, x)| (i as u32, x.1))
        .collect()
}
