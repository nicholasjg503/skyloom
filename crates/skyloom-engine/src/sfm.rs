//! Global structure from motion.
//!
//! Instead of adding photos one at a time, all rotations are averaged at once,
//! positions come from GPS and the pairwise directions, and a few rounds of
//! bundle adjustment finish the job.
use crate::{
    bundle::{self, Obs, Problem, NL},
    geometry::*,
    matching::Pair,
};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

/// A surveyed ground point and where it was marked in photos.
#[derive(Clone, Debug)]
pub struct Gcp {
    pub name: String,
    pub pos: V3,
    /// (photo, normalised image coordinates)
    pub obs: Vec<(usize, V2)>,
}

pub struct Input<'a> {
    pub lenses: Vec<Lens>,
    /// True where the focal length is only a guess.
    pub focal_unknown: Vec<bool>,
    pub group: Vec<usize>,
    /// Measured position and standard deviations in the local frame.
    pub gps: Vec<Option<(V3, V3)>>,
    /// Normalised keypoint coordinates per photo.
    pub kps: Vec<&'a [V2]>,
    pub pairs: Vec<Pair>,
    pub gcps: Vec<Gcp>,
    pub fix_lens: bool,
}

#[derive(Clone, Debug)]
pub struct Point {
    pub x: V3,
    /// (photo, keypoint)
    pub obs: Vec<(u32, u32)>,
}

pub struct Recon {
    pub lenses: Vec<Lens>,
    pub poses: Vec<Option<Pose>>,
    pub points: Vec<Point>,
    /// RMS reprojection error in pixels.
    pub rms_px: f64,
    pub gps_rms: Option<[f64; 3]>,
    /// (name, error in metres)
    /// Name, error, and whether the point was used to place the map.
    pub gcp_err: Vec<(String, V3, bool)>,
}

struct Edge {
    a: usize,
    b: usize,
    r: M3,
    t: V3,
    w: f64,
}

pub fn run(inp: &Input, log: &(dyn Fn(String) + Sync)) -> anyhow::Result<Recon> {
    let n = inp.group.len();
    let edges = consistent_edges(n, &inp.pairs);
    let comp = largest_component(n, &edges);
    let used = comp.iter().filter(|c| **c).count();
    anyhow::ensure!(
        used >= 3,
        "Not enough of the photos overlap to build a map. Fly with at least 60% overlap, and check that the photos are sharp."
    );
    if used < n {
        log(format!("{} of {n} photos do not connect to the rest and will be tried again later", n - used));
    }
    let edges: Vec<Edge> = edges.into_iter().filter(|e| comp[e.a] && comp[e.b]).collect();
    let mut rot = average_rotations(n, &edges, &comp);
    let have_gps = (0..n).filter(|&i| comp[i] && inp.gps[i].is_some()).count() >= 3;
    let g = world_alignment(inp, &edges, &rot, &comp, have_gps);
    for r in rot.iter_mut() {
        *r *= g.transpose();
    }
    let cen = solve_positions(inp, &edges, &rot, &comp, have_gps);
    let mut poses: Vec<Option<Pose>> = (0..n).map(|i| comp[i].then(|| Pose { r: rot[i], c: cen[i] })).collect();
    let mut lenses = inp.lenses.clone();
    let tracks = build_tracks(inp);
    log(format!("{} tie points across {used} photos", tracks.len()));

    // (reprojection limit, tracks per photo, iterations, lens parameters)
    let none = [false; NL];
    let some = [true, false, false, true, false, false, false, false];
    let most = [true, true, true, true, true, false, false, false];
    let all = [true; NL];
    let lim = |f| if inp.fix_lens { none } else { f };
    let mut gps = inp.gps.clone();
    let mut gcps = inp.gcps.clone();
    let mut aligned_gcp = false;
    let stages = [(0.05, 250, 12, none), (0.015, 300, 12, some), (0.005, 400, 12, most), (0.0025, 600, 12, all), (0.0012, 900, 15, all)];
    for (si, (thr, per, iters, free)) in stages.iter().enumerate() {
        let pts = triangulate(&tracks, &poses, &lenses, inp, *thr);
        if si >= 2 {
            let added = resect(inp, &tracks, &pts, &mut poses, &lenses);
            if added > 0 {
                log(format!("recovered {added} more photos"));
            }
        }
        if si >= 2 && !aligned_gcp && gcps.len() >= 3 {
            aligned_gcp = align_to_gcps(&mut gcps, &mut poses, &lenses, inp, &mut gps, si == 4, log);
        }
        let pts = if aligned_gcp { triangulate(&tracks, &poses, &lenses, inp, *thr) } else { pts };
        let sub = choose(&pts, per, inp);
        adjust(inp, &mut poses, &mut lenses, &sub, &gps, if aligned_gcp { &gcps } else { &[] }, *iters, lim(*free), *thr);
        let kept = triangulate(&tracks, &poses, &lenses, inp, *thr * 1.5);
        drop_weak(&mut poses, &kept);
    }
    let mut points = triangulate(&tracks, &poses, &lenses, inp, 0.0008);
    // A last pass on clean data only.
    let sub = choose(&points, &900, inp);
    adjust(inp, &mut poses, &mut lenses, &sub, &gps, if aligned_gcp { &gcps } else { &[] }, 10, lim(all), 0.0008);
    points = {
        let _ = points;
        triangulate(&tracks, &poses, &lenses, inp, 0.0008)
    };

    let (mut s, mut k) = (0.0, 0usize);
    for p in &points {
        for &(i, f) in &p.obs {
            let i = i as usize;
            let l = &lenses[inp.group[i]];
            if let Some(q) = poses[i].as_ref().and_then(|c| c.project(l, &p.x)) {
                s += (q - inp.kps[i][f as usize]).norm_squared() * l.long().powi(2);
                k += 1;
            }
        }
    }
    anyhow::ensure!(points.len() > 50, "The camera positions could not be worked out. The photos may be blurred or overlap too little.");
    let dg: Vec<V3> = (0..n).filter_map(|i| Some(poses[i]?.c - inp.gps[i]?.0)).collect();
    let gps_rms = (!dg.is_empty()).then(|| std::array::from_fn(|a| (dg.iter().map(|d| d[a] * d[a]).sum::<f64>() / dg.len() as f64).sqrt()));
    let gcp_err = inp
        .gcps
        .iter()
        .filter_map(|g| Some((g.name.clone(), locate(g, &poses, &lenses, &inp.group)? - g.pos, aligned_gcp && gcps.iter().any(|u| u.name == g.name))))
        .collect();
    Ok(Recon { lenses, poses, points, rms_px: (s / k.max(1) as f64).sqrt(), gps_rms, gcp_err })
}

/// Weighs each pair by whether loops of three photos through it close.
fn consistent_edges(n: usize, pairs: &[Pair]) -> Vec<Edge> {
    let mut adj: Vec<FxHashMap<usize, M3>> = vec![Default::default(); n];
    for p in pairs {
        adj[p.a].insert(p.b, p.rel.r);
        adj[p.b].insert(p.a, p.rel.r.transpose());
    }
    pairs
        .par_iter()
        .filter_map(|p| {
            let (mut good, mut all) = (0.0, 0.0);
            for (c, r_ac) in &adj[p.a] {
                if let Some(r_bc) = adj[p.b].get(c) {
                    let e = log(&(r_bc.transpose() * r_ac * p.rel.r.transpose())).norm();
                    all += 1.0;
                    good += (1.0 - e / 0.12).max(0.0);
                }
            }
            let q: f64 = if all >= 2.0 { good / all } else { 0.35 };
            (q > 0.12).then(|| Edge { a: p.a, b: p.b, r: p.rel.r, t: p.rel.t, w: (p.m.len() as f64).min(400.0) * q })
        })
        .collect()
}

fn largest_component(n: usize, edges: &[Edge]) -> Vec<bool> {
    let mut uf = Uf::new(n);
    for e in edges {
        uf.join(e.a, e.b);
    }
    let mut size = vec![0; n];
    for i in 0..n {
        size[uf.root(i)] += 1;
    }
    let top = (0..n).max_by_key(|&i| size[i]).unwrap_or(0);
    (0..n).map(|i| uf.root(i) == top).collect()
}

struct Uf(Vec<usize>);
impl Uf {
    fn new(n: usize) -> Self {
        Self((0..n).collect())
    }
    fn root(&mut self, mut i: usize) -> usize {
        while self.0[i] != i {
            self.0[i] = self.0[self.0[i]];
            i = self.0[i];
        }
        i
    }
    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        self.0[a.max(b)] = a.min(b);
    }
}

fn average_rotations(n: usize, edges: &[Edge], comp: &[bool]) -> Vec<M3> {
    let mut adj: Vec<Vec<usize>> = vec![vec![]; n];
    for (i, e) in edges.iter().enumerate() {
        adj[e.a].push(i);
        adj[e.b].push(i);
    }
    // Strongest-first spanning tree for the starting point.
    let mut rot = vec![M3::identity(); n];
    let mut seen: Vec<bool> = comp.iter().map(|c| !c).collect();
    let deg = |i: usize| adj[i].iter().map(|&e| edges[e].w).sum::<f64>();
    let root = (0..n).filter(|&i| comp[i]).max_by(|&a, &b| deg(a).total_cmp(&deg(b))).unwrap();
    seen[root] = true;
    let mut heap = std::collections::BinaryHeap::new();
    let push = |heap: &mut std::collections::BinaryHeap<(u64, usize)>, i: usize| {
        for &e in &adj[i] {
            heap.push(((edges[e].w * 1e3) as u64, e));
        }
    };
    push(&mut heap, root);
    while let Some((_, e)) = heap.pop() {
        let e = &edges[e];
        let next = match (seen[e.a], seen[e.b]) {
            (true, false) => {
                rot[e.b] = e.r * rot[e.a];
                e.b
            }
            (false, true) => {
                rot[e.a] = e.r.transpose() * rot[e.b];
                e.a
            }
            _ => continue,
        };
        seen[next] = true;
        push(&mut heap, next);
    }
    for it in 0..40 {
        let res: Vec<(V3, f64)> = edges
            .iter()
            .map(|e| {
                let r = log(&(rot[e.b].transpose() * e.r * rot[e.a]));
                let m = r.norm();
                let w = if it < 15 { 1.0 / m.max(0.002) } else { 1.0 / (1.0 + (m / 0.02).powi(2)) };
                (r, e.w.sqrt() * w)
            })
            .collect();
        let mut diag = vec![1e-9; n];
        for (e, r) in edges.iter().zip(&res) {
            diag[e.a] += r.1;
            diag[e.b] += r.1;
        }
        let mut step = vec![V3::zeros(); n];
        for ax in 0..3 {
            let mut b = vec![0.0; n];
            for (e, r) in edges.iter().zip(&res) {
                b[e.a] += r.1 * r.0[ax];
                b[e.b] -= r.1 * r.0[ax];
            }
            let x = bundle::pcg(
                |x| {
                    let mut y: Vec<f64> = x.iter().map(|v| v * 1e-9).collect();
                    for (e, r) in edges.iter().zip(&res) {
                        let d = r.1 * (x[e.a] - x[e.b]);
                        y[e.a] += d;
                        y[e.b] -= d;
                    }
                    y
                },
                |r| r.iter().zip(&diag).map(|(a, d)| a / d).collect(),
                &b,
                300,
                1e-7,
            );
            for i in 0..n {
                step[i][ax] = x[i];
            }
        }
        let mut big = 0.0f64;
        for i in 0..n {
            big = big.max(step[i].norm());
            rot[i] = orthonormal(&(rot[i] * exp(&-step[i])));
        }
        if big < 1e-5 && it >= 15 {
            break;
        }
    }
    rot
}

/// Rotation taking the averaged frame to the world.
fn world_alignment(inp: &Input, edges: &[Edge], rot: &[M3], comp: &[bool], have_gps: bool) -> M3 {
    let mut dirs: Vec<(V3, V3)> = vec![];
    if have_gps {
        for e in edges {
            if let (Some(a), Some(b)) = (&inp.gps[e.a], &inp.gps[e.b]) {
                let g = b.0 - a.0;
                if g.norm() > 4.0 * a.1.x.min(1.5) {
                    dirs.push((-(rot[e.b].transpose() * e.t), g.normalize()));
                }
            }
        }
    }
    let looks: Vec<V3> = (0..rot.len()).filter(|&i| comp[i]).map(|i| rot[i].transpose() * V3::z()).collect();
    let down = looks.iter().sum::<V3>() / looks.len() as f64;
    let mut g = M3::identity();
    let mut w = vec![1.0; dirs.len()];
    for _ in 0..20 {
        let mut b = M3::zeros();
        for ((d, q), w) in dirs.iter().zip(&w) {
            b += *w * q * d.transpose();
        }
        // Survey photos look mostly down; this settles single flight lines.
        b += (0.03 * dirs.len() as f64 + 1e-3) * V3::new(0.0, 0.0, -1.0) * down.transpose();
        g = orthonormal(&b);
        for ((d, q), w) in dirs.iter().zip(w.iter_mut()) {
            *w = 1.0 / ((g * d - q).norm_squared() / 0.01 + 1.0);
        }
    }
    g
}

fn solve_positions(inp: &Input, edges: &[Edge], rot: &[M3], comp: &[bool], have_gps: bool) -> Vec<V3> {
    let n = rot.len();
    let dir: Vec<V3> = edges.iter().map(|e| -(rot[e.b].transpose() * e.t).normalize()).collect();
    let mut c: Vec<V3> = inp.gps.iter().map(|g| g.map_or(V3::zeros(), |g| g.0)).collect();
    let mean = {
        let k: Vec<V3> = inp.gps.iter().flatten().map(|g| g.0).collect();
        if k.is_empty() { V3::zeros() } else { k.iter().sum::<V3>() / k.len() as f64 }
    };
    for i in 0..n {
        if inp.gps[i].is_none() {
            c[i] = mean;
        }
    }
    let mut w: Vec<f64> = edges.iter().map(|e| e.w.sqrt()).collect();
    for it in 0..60 {
        let s: Vec<f64> = edges
            .iter()
            .zip(&dir)
            .map(|(e, d)| {
                let v = d.dot(&(c[e.b] - c[e.a]));
                if have_gps { v.max(0.1) } else { v.max(1.0) }
            })
            .collect();
        let prior: Vec<f64> = (0..n)
            .map(|i| match &inp.gps[i] {
                Some(g) if have_gps => {
                    let d = (c[i] - g.0).norm() / g.1.x.max(1.0);
                    4.0 / (1.0 + (d / 5.0).powi(2))
                }
                _ => 1e-7,
            })
            .collect();
        let mut diag = prior.clone();
        for (e, w) in edges.iter().zip(&w) {
            diag[e.a] += w;
            diag[e.b] += w;
        }
        let mut next = c.clone();
        let mut moved = 0.0f64;
        for ax in 0..3 {
            let mut b: Vec<f64> = (0..n).map(|i| prior[i] * inp.gps[i].map_or(0.0, |g| g.0[ax])).collect();
            for (k, e) in edges.iter().enumerate() {
                let v = w[k] * s[k] * dir[k][ax];
                b[e.b] += v;
                b[e.a] -= v;
            }
            let x = bundle::pcg(
                |x| {
                    let mut y: Vec<f64> = x.iter().zip(&prior).map(|(a, p)| a * p).collect();
                    for (e, w) in edges.iter().zip(&w) {
                        let d = w * (x[e.a] - x[e.b]);
                        y[e.a] += d;
                        y[e.b] -= d;
                    }
                    y
                },
                |r| r.iter().zip(&diag).map(|(a, d)| a / d.max(1e-12)).collect(),
                &b,
                400,
                1e-7,
            );
            for i in 0..n {
                if comp[i] {
                    next[i][ax] = x[i];
                }
            }
        }
        for i in 0..n {
            moved = moved.max((next[i] - c[i]).norm());
        }
        c = next;
        let floor = if have_gps { 0.3 } else { 0.05 };
        for (k, e) in edges.iter().enumerate() {
            let d = c[e.b] - c[e.a];
            let r = (d - dir[k] * dir[k].dot(&d)).norm();
            w[k] = e.w.sqrt() / (r + floor) * floor;
        }
        if it > 10 && moved < 1e-3 {
            break;
        }
    }
    c
}

/// Joins pairwise matches into multi-photo tracks.
fn build_tracks(inp: &Input) -> Vec<Vec<(u32, u32)>> {
    let mut base = vec![0usize; inp.kps.len() + 1];
    for (i, k) in inp.kps.iter().enumerate() {
        base[i + 1] = base[i] + k.len();
    }
    let mut uf = Uf::new(*base.last().unwrap());
    for p in &inp.pairs {
        for &(a, b) in &p.m {
            uf.join(base[p.a] + a as usize, base[p.b] + b as usize);
        }
    }
    let mut map: FxHashMap<usize, Vec<(u32, u32)>> = Default::default();
    for i in 0..inp.kps.len() {
        for k in 0..inp.kps[i].len() {
            let id = base[i] + k;
            let r = uf.root(id);
            if r != id || uf.0[id] != id {
                map.entry(r).or_default().push((i as u32, k as u32));
            }
        }
    }
    let mut out: Vec<Vec<(u32, u32)>> = map
        .into_iter()
        .filter_map(|(r, mut v)| {
            let i = base.partition_point(|&b| b <= r) - 1;
            v.push((i as u32, (r - base[i]) as u32));
            v.sort_unstable();
            // Two keypoints of one photo in a track mean a wrong match somewhere.
            let before = v.len();
            v.dedup_by_key(|x| x.0);
            (v.len() >= 2 && before - v.len() <= v.len() / 4).then_some(v)
        })
        .collect();
    out.sort_unstable();
    out
}

fn triangulate(tracks: &[Vec<(u32, u32)>], poses: &[Option<Pose>], lenses: &[Lens], inp: &Input, thr: f64) -> Vec<Point> {
    tracks
        .par_iter()
        .with_min_len(256)
        .filter_map(|t| {
            let mut v: Vec<(u32, u32, V3, V3)> = t
                .iter()
                .filter_map(|&(i, k)| {
                    let p = poses[i as usize].as_ref()?;
                    let u = lenses[inp.group[i as usize]].undistort(inp.kps[i as usize][k as usize]);
                    Some((i, k, p.c, (p.r.transpose() * V3::new(u.x, u.y, 1.0)).normalize()))
                })
                .collect();
            while v.len() >= 2 {
                let x = intersect(&v.iter().map(|r| (r.2, r.3)).collect::<Vec<_>>())?;
                let err: Vec<f64> = v
                    .iter()
                    .map(|r| {
                        let i = r.0 as usize;
                        poses[i].unwrap().project(&lenses[inp.group[i]], &x).map_or(f64::MAX, |q| (q - inp.kps[i][r.1 as usize]).norm())
                    })
                    .collect();
                let worst = (0..v.len()).max_by(|&a, &b| err[a].total_cmp(&err[b])).unwrap();
                if err[worst] > thr {
                    if v.len() == 2 {
                        return None;
                    }
                    v.swap_remove(worst);
                    continue;
                }
                // Needs a usable intersection angle.
                let mut cmin = 1.0f64;
                for a in 0..v.len() {
                    for b in 0..a {
                        cmin = cmin.min(v[a].3.dot(&v[b].3));
                    }
                }
                if cmin > 0.9994 {
                    return None;
                }
                v.sort_unstable_by_key(|r| r.0);
                return Some(Point { x, obs: v.iter().map(|r| (r.0, r.1)).collect() });
            }
            None
        })
        .collect()
}

/// A well-spread subset, long tracks first, about `per` per photo.
fn choose<'p>(pts: &'p [Point], per: &usize, inp: &Input) -> Vec<&'p Point> {
    const N: usize = 10;
    let cap = per.div_ceil(N * N * 3 / 4);
    let mut order: Vec<&Point> = pts.iter().collect();
    order.sort_by_key(|p| std::cmp::Reverse(p.obs.len()));
    let mut fill = vec![[0u16; N * N]; inp.kps.len()];
    order
        .into_iter()
        .filter(|p| {
            let cells: Vec<(usize, usize)> = p
                .obs
                .iter()
                .map(|&(i, k)| {
                    let q = inp.kps[i as usize][k as usize];
                    let f = |v: f64| (((v + 0.5) * N as f64) as usize).min(N - 1);
                    (i as usize, f(q.y) * N + f(q.x))
                })
                .collect();
            let want = cells.iter().filter(|c| (fill[c.0][c.1] as usize) < cap).count() * 2 >= cells.len();
            if want {
                cells.iter().for_each(|c| fill[c.0][c.1] += 1);
            }
            want
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn adjust(
    inp: &Input,
    poses: &mut [Option<Pose>],
    lenses: &mut [Lens],
    pts: &[&Point],
    gps: &[Option<(V3, V3)>],
    gcps: &[Gcp],
    iters: usize,
    free: [bool; NL],
    thr: f64,
) {
    let ids: Vec<usize> = (0..poses.len()).filter(|&i| poses[i].is_some()).collect();
    let mut idx = vec![u32::MAX; poses.len()];
    for (k, &i) in ids.iter().enumerate() {
        idx[i] = k as u32;
    }
    let mut ps: Vec<Pose> = ids.iter().map(|&i| poses[i].unwrap()).collect();
    let group: Vec<usize> = ids.iter().map(|&i| inp.group[i]).collect();
    let mut x: Vec<V3> = pts.iter().map(|p| p.x).collect();
    let mut obs: Vec<Obs> = vec![];
    for (p, q) in pts.iter().enumerate() {
        for &(i, k) in &q.obs {
            obs.push(Obs { cam: idx[i as usize], pt: p as u32, uv: inp.kps[i as usize][k as usize], w: 1.0 });
        }
    }
    let mut pt_prior = vec![];
    for g in gcps {
        let id = x.len() as u32;
        let seen: Vec<_> = g.obs.iter().filter(|o| idx[o.0] != u32::MAX).collect();
        if seen.len() < 2 {
            continue;
        }
        x.push(g.pos);
        pt_prior.push((id, g.pos, V3::repeat(0.02)));
        for o in seen {
            obs.push(Obs { cam: idx[o.0], pt: id, uv: o.1, w: 0.5 });
        }
    }
    let prior: Vec<_> = ids.iter().map(|&i| gps[i]).collect();
    let lp: Vec<_> = inp
        .lenses
        .iter()
        .zip(&inp.focal_unknown)
        .map(|(l, unk)| {
            let f = l.p[0] * if *unk { 0.4 } else { 0.04 };
            (l.p, [f, 0.012, 0.012, 0.15, 0.15, 0.004, 0.004, 0.15])
        })
        .collect();
    let sigma = (thr / 6.0).max(1.2e-4);
    Problem {
        poses: &mut ps,
        lenses,
        group: &group,
        pts: &mut x,
        obs: &obs,
        cam_prior: &prior,
        pt_prior: &pt_prior,
        lens_prior: &lp,
        free,
        sigma,
        huber: 2.0,
    }
    .solve(iters);
    for (k, &i) in ids.iter().enumerate() {
        poses[i] = Some(ps[k]);
    }
}

fn drop_weak(poses: &mut [Option<Pose>], pts: &[Point]) {
    let mut n = vec![0; poses.len()];
    for p in pts {
        for o in &p.obs {
            n[o.0 as usize] += 1;
        }
    }
    for (p, n) in poses.iter_mut().zip(n) {
        if n < 12 {
            *p = None;
        }
    }
}

/// Places photos that are missing using points the others already agree on.
fn resect(inp: &Input, tracks: &[Vec<(u32, u32)>], pts: &[Point], poses: &mut [Option<Pose>], lenses: &[Lens]) -> usize {
    let missing: Vec<usize> = (0..poses.len()).filter(|&i| poses[i].is_none()).collect();
    if missing.is_empty() {
        return 0;
    }
    let at: FxHashMap<(u32, u32), V3> = pts.iter().flat_map(|p| p.obs.iter().map(move |o| (*o, p.x))).collect();
    let found: Vec<(usize, Pose)> = missing
        .par_iter()
        .filter_map(|&i| {
            let l = &lenses[inp.group[i]];
            let mut corr: Vec<(V2, V3)> = vec![];
            for t in tracks {
                if let Ok(k) = t.binary_search_by_key(&(i as u32), |o| o.0) {
                    if let Some(x) = t.iter().find_map(|o| at.get(o)) {
                        corr.push((inp.kps[i][t[k].1 as usize], *x));
                    }
                }
            }
            if corr.len() < 15 {
                return None;
            }
            // Start from each placed neighbour and keep the best fit.
            let mut best: Option<(usize, Pose)> = None;
            let near = inp.pairs.iter().filter_map(|p| {
                let (j, r) = if p.a == i { (p.b, p.rel.r.transpose()) } else if p.b == i { (p.a, p.rel.r) } else { return None };
                let q = poses[j]?;
                Some(Pose { r: r * q.r, c: inp.gps[i].map_or(q.c, |g| g.0) })
            });
            for mut p in near.take(12) {
                for thr in [0.08, 0.03, 0.01, 0.003, 0.003] {
                    for _ in 0..4 {
                        let (mut h, mut g) = (nalgebra::SMatrix::<f64, 6, 6>::zeros(), nalgebra::SVector::<f64, 6>::zeros());
                        for (uv, x) in &corr {
                            let q = p.cam(x);
                            if q.z <= 0.0 {
                                continue;
                            }
                            let e = l.distort(q.x / q.z, q.y / q.z) - uv;
                            let w = 1.0 / (1.0 + e.norm_squared() / (thr * thr));
                            let jq = l.distort_jac(q.x / q.z, q.y / q.z) * dproj(&q);
                            let mut j = nalgebra::SMatrix::<f64, 2, 6>::zeros();
                            j.fixed_view_mut::<2, 3>(0, 0).copy_from(&(jq * -skew(&q)));
                            j.fixed_view_mut::<2, 3>(0, 3).copy_from(&(jq * -p.r));
                            h += w * w * j.tr_mul(&j);
                            g += w * w * j.tr_mul(&e);
                        }
                        for a in 0..6 {
                            h[(a, a)] *= 1.0 + 1e-4;
                        }
                        let Some(c) = h.cholesky() else { break };
                        let d = -c.solve(&g);
                        p.r = orthonormal(&(exp(&V3::new(d[0], d[1], d[2])) * p.r));
                        p.c += V3::new(d[3], d[4], d[5]);
                    }
                }
                let k = corr.iter().filter(|(uv, x)| p.project(l, x).is_some_and(|q| (q - uv).norm() < 0.004)).count();
                if k >= 15 && k * 2 > corr.len() && best.as_ref().is_none_or(|b| k > b.0) {
                    best = Some((k, p));
                }
            }
            best.map(|b| (i, b.1))
        })
        .collect();
    let n = found.len();
    for (i, p) in found {
        poses[i] = Some(p);
    }
    n
}

fn locate(g: &Gcp, poses: &[Option<Pose>], lenses: &[Lens], group: &[usize]) -> Option<V3> {
    let rays: Vec<(V3, V3)> = g
        .obs
        .iter()
        .filter_map(|(i, uv)| {
            let p = poses[*i].as_ref()?;
            let u = lenses[group[*i]].undistort(*uv);
            Some((p.c, (p.r.transpose() * V3::new(u.x, u.y, 1.0)).normalize()))
        })
        .collect();
    if rays.len() < 2 {
        return None;
    }
    intersect(&rays)
}

/// Moves the reconstruction onto the control points with a similarity
/// transform. Afterwards control replaces GPS as the position reference.
fn align_to_gcps(
    gcps: &mut Vec<Gcp>,
    poses: &mut [Option<Pose>],
    lenses: &[Lens],
    inp: &Input,
    gps: &mut [Option<(V3, V3)>],
    last_try: bool,
    log: &(dyn Fn(String) + Sync),
) -> bool {
    let seen: Vec<(usize, V3, V3)> = gcps
        .iter()
        .enumerate()
        .filter_map(|(i, g)| Some((i, locate(g, poses, lenses, &inp.group)?, g.pos)))
        .collect();
    if seen.len() < 3 {
        if last_try {
            log("control points are not used: at least 3 are needed, each marked in two or more photos".into());
        }
        return false;
    }
    let mut keep: Vec<(usize, V3, V3)> = seen.clone();
    let (mut s, mut r, mut t);
    loop {
        (s, r, t) = similarity(&keep.iter().map(|k| (k.1, k.2)).collect::<Vec<_>>());
        let err: Vec<f64> = keep.iter().map(|k| (s * r * k.1 + t - k.2).norm()).collect();
        let mut sorted = err.clone();
        sorted.sort_by(f64::total_cmp);
        let med = sorted[sorted.len() / 2].max(0.1);
        let w = (0..err.len()).max_by(|&a, &b| err[a].total_cmp(&err[b])).unwrap();
        if keep.len() <= 4 || err[w] < 8.0 * med {
            break;
        }
        log(format!("control point {} is {:.1} m off and will be ignored", gcps[keep[w].0].name, err[w]));
        keep.swap_remove(w);
    }
    // Points in a line do not fix the tilt.
    let m = keep.iter().map(|k| k.2).sum::<V3>() / keep.len() as f64;
    let cov = keep.iter().map(|k| (k.2 - m) * (k.2 - m).transpose()).sum::<M3>();
    let mut ev: Vec<f64> = cov.symmetric_eigenvalues().iter().copied().collect();
    ev.sort_by(f64::total_cmp);
    let spread = ev[1] > 1e-3 * ev[2];
    if !spread {
        if last_try {
            log("control points are nearly in a line; GPS is kept to hold the tilt".into());
        }
        return false;
    }
    let ok: Vec<usize> = keep.iter().map(|k| k.0).collect();
    let mut i = 0;
    gcps.retain(|_| {
        i += 1;
        ok.contains(&(i - 1))
    });
    for p in poses.iter_mut().flatten() {
        p.c = s * r * p.c + t;
        p.r *= r.transpose();
    }
    for g in gps.iter_mut() {
        // Keep GPS only as a very loose hint so that it cannot pull on control.
        if let Some((_, sd)) = g {
            *sd = sd.map(|v| v.max(1.0) * 100.0);
        }
    }
    log(format!("aligned to {} ground control points", ok.len()));
    true
}

/// Least-squares similarity mapping the first of each pair to the second.
pub fn similarity(p: &[(V3, V3)]) -> (f64, M3, V3) {
    let n = p.len() as f64;
    let ma = p.iter().map(|x| x.0).sum::<V3>() / n;
    let mb = p.iter().map(|x| x.1).sum::<V3>() / n;
    let h = p.iter().map(|x| (x.1 - mb) * (x.0 - ma).transpose()).sum::<M3>();
    let r = orthonormal(&h);
    let s = p.iter().map(|x| (x.1 - mb).dot(&(r * (x.0 - ma)))).sum::<f64>() / p.iter().map(|x| (x.0 - ma).norm_squared()).sum::<f64>().max(1e-12);
    (s, r, mb - s * r * ma)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similarity_is_exact_on_clean_points() {
        let (s, r, t) = (1.7, exp(&V3::new(0.2, -0.5, 1.0)), V3::new(3.0, -2.0, 9.0));
        let a = [V3::new(0.0, 0.0, 0.0), V3::new(5.0, 1.0, 0.0), V3::new(-2.0, 4.0, 1.0), V3::new(1.0, 1.0, 3.0)];
        let (s2, r2, t2) = similarity(&a.map(|p| (p, s * r * p + t)));
        assert!((s - s2).abs() < 1e-9 && (r - r2).norm() < 1e-9 && (t - t2).norm() < 1e-9);
    }
}
