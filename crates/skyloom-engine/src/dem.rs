//! Elevation grids: fusing stereo points into a surface, finding the ground.
use crate::{dense::push_pull, geometry::V3};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::sync::Mutex;

/// A north-up height grid in local coordinates. NaN means no data.
#[derive(Clone)]
pub struct Grid {
    pub w: usize,
    pub h: usize,
    pub cell: f64,
    /// Outer corner of the top-left cell.
    pub x0: f64,
    pub y0: f64,
    pub z: Vec<f32>,
}

impl Grid {
    pub fn new(b: [f64; 4], cell: f64) -> Self {
        let x0 = (b[0] / cell).floor() * cell;
        let y0 = (b[3] / cell).ceil() * cell;
        let w = ((b[2] - x0) / cell).ceil().max(1.0) as usize;
        let h = ((y0 - b[1]) / cell).ceil().max(1.0) as usize;
        Self { w, h, cell, x0, y0, z: vec![f32::NAN; w * h] }
    }
    #[inline]
    pub fn at(&self, x: f64, y: f64) -> Option<usize> {
        let (u, v) = ((x - self.x0) / self.cell, (self.y0 - y) / self.cell);
        (u >= 0.0 && v >= 0.0 && u < self.w as f64 && v < self.h as f64).then(|| v as usize * self.w + u as usize)
    }
    /// Bilinear height; falls back to the nearest cell beside gaps.
    #[inline]
    pub fn sample(&self, x: f64, y: f64) -> f32 {
        let (u, v) = ((x - self.x0) / self.cell - 0.5, (self.y0 - y) / self.cell - 0.5);
        let (iu, iv) = (u.floor(), v.floor());
        if iu < 0.0 || iv < 0.0 || iu + 1.0 >= self.w as f64 || iv + 1.0 >= self.h as f64 {
            return self.at(x, y).map_or(f32::NAN, |i| self.z[i]);
        }
        let i = iv as usize * self.w + iu as usize;
        let (fu, fv) = ((u - iu) as f32, (v - iv) as f32);
        let q = (self.z[i] * (1.0 - fu) + self.z[i + 1] * fu) * (1.0 - fv)
            + (self.z[i + self.w] * (1.0 - fu) + self.z[i + self.w + 1] * fu) * fv;
        if q.is_nan() {
            self.at(x, y).map_or(f32::NAN, |i| self.z[i])
        } else {
            q
        }
    }
    pub fn center(&self, i: usize) -> (f64, f64) {
        (self.x0 + ((i % self.w) as f64 + 0.5) * self.cell, self.y0 - ((i / self.w) as f64 + 0.5) * self.cell)
    }
    /// Cuts empty rows and columns off the edges, and the same from `also`.
    pub fn trim(&mut self, also: &mut Grid) {
        let (w, h) = (self.w, self.h);
        let full = |y: usize| self.z[y * w..(y + 1) * w].iter().any(|v| !v.is_nan());
        let (Some(y0), Some(y1)) = ((0..h).find(|y| full(*y)), (0..h).rev().find(|y| full(*y))) else { return };
        let (mut x0, mut x1) = (w, 0);
        for row in self.z.chunks(w) {
            if let Some(a) = row.iter().position(|v| !v.is_nan()) {
                x0 = x0.min(a);
                x1 = x1.max(row.iter().rposition(|v| !v.is_nan()).unwrap());
            }
        }
        for g in [self, also] {
            g.z = (y0..=y1).flat_map(|y| g.z[y * w + x0..=y * w + x1].iter().copied()).collect();
            (g.w, g.h) = (x1 - x0 + 1, y1 - y0 + 1);
            g.x0 += x0 as f64 * g.cell;
            g.y0 -= y0 as f64 * g.cell;
        }
    }
    /// Resamples to another cell size with the same corner.
    pub fn resample(&self, cell: f64) -> Grid {
        let w = ((self.w as f64 * self.cell) / cell).round().max(1.0) as usize;
        let h = ((self.h as f64 * self.cell) / cell).round().max(1.0) as usize;
        let mut g = Grid { w, h, cell, x0: self.x0, y0: self.y0, z: vec![f32::NAN; w * h] };
        let k = (cell / self.cell).round().max(1.0) as usize;
        g.z.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            for (x, o) in row.iter_mut().enumerate() {
                let (px, py) = (g.x0 + (x as f64 + 0.5) * cell, g.y0 - (y as f64 + 0.5) * cell);
                // Average when shrinking.
                let (mut s, mut n) = (0.0f64, 0);
                for j in 0..k {
                    for i in 0..k {
                        let d = |i: usize| ((i as f64 + 0.5) / k as f64 - 0.5) * cell;
                        let v = self.sample(px + d(i), py + d(j));
                        if !v.is_nan() {
                            s += v as f64;
                            n += 1;
                        }
                    }
                }
                if n > 0 {
                    *o = (s / n as f64) as f32;
                }
            }
        });
        g
    }
}

const K: usize = 14;
const BAND: usize = 32;
const VOX_SHARDS: usize = 64;

#[derive(Clone, Copy)]
struct Voxel {
    p: [f32; 3],
    c: [u32; 3],
    n: u16,
    pair: u16,
    multi: bool,
}

/// Collects points from many stereo pairs. Each pair votes at most once per
/// cell, so a cell ends up with independent height measurements.
pub struct Fusion {
    pub grid: Grid,
    zmin: f64,
    zstep: f64,
    bands: Vec<Mutex<(Vec<u8>, Vec<u16>)>>,
    vox: Option<Vec<Mutex<FxHashMap<u64, Voxel>>>>,
    vcell: f64,
}

/// One pair's contribution, built without locks.
pub struct Patch<'a> {
    f: &'a Fusion,
    id: u16,
    cells: FxHashMap<u32, (f32, u16)>,
    tol: f32,
    vox: Vec<Vec<(u64, V3, [u8; 3])>>,
}

impl Fusion {
    pub fn new(grid: Grid, zmin: f64, zmax: f64, voxel: Option<f64>) -> Self {
        let n = grid.h.div_ceil(BAND);
        let bands = (0..n)
            .map(|b| {
                let c = grid.w * BAND.min(grid.h - b * BAND);
                Mutex::new((vec![0u8; c], vec![0u16; c * K]))
            })
            .collect();
        Self {
            grid,
            zmin,
            zstep: ((zmax - zmin) / 65000.0).max(0.001),
            bands,
            vox: voxel.map(|_| (0..VOX_SHARDS).map(|_| Default::default()).collect()),
            vcell: voxel.unwrap_or(1.0),
        }
    }

    pub fn patch(&self, id: usize) -> Patch<'_> {
        Patch { f: self, id: id as u16, cells: Default::default(), tol: (self.grid.cell * 4.0) as f32, vox: vec![vec![]; VOX_SHARDS] }
    }

    /// Settles each cell on the best-supported height. The second grid holds the
    /// lowest height that two pairs agree on, which under trees is often the
    /// ground seen through a gap.
    pub fn finish(&self) -> (Grid, Grid) {
        let mut g = self.grid.clone();
        let mut lowest = self.grid.clone();
        let tol = ((g.cell * 5.0) / self.zstep).max(1.0) as u16;
        let w = g.w;
        let mut support = vec![0u8; w * g.h];
        g.z.par_chunks_mut(w * BAND).zip(lowest.z.par_chunks_mut(w * BAND)).zip(support.par_chunks_mut(w * BAND)).zip(&self.bands).for_each(|(((zs, ls), sup), b)| {
            let b = b.lock().unwrap();
            for i in 0..zs.len() {
                let n = (b.0[i] as usize).min(K);
                if n == 0 {
                    continue;
                }
                let mut v: [u16; K] = b.1[i * K..i * K + K].try_into().unwrap();
                let v = &mut v[..n];
                v.sort_unstable();
                if let Some(p) = v.windows(2).find(|p| p[1] - p[0] <= tol / 2) {
                    ls[i] = (self.zmin + (p[0] as f64 + p[1] as f64) / 2.0 * self.zstep) as f32;
                }
                // Largest group within the tolerance; a well-supported higher
                // group wins, because a surface model keeps roofs over ground.
                let (mut bi, mut bn) = (0, 0);
                let mut e = 0;
                for s in 0..n {
                    while e < n && v[e] - v[s] <= tol {
                        e += 1;
                    }
                    let c = e - s;
                    if c > bn || (v[s] > v[bi + bn - 1] && c >= 2 && c * 10 >= bn * 6) {
                        (bi, bn) = (s, c);
                    }
                }
                let m = if bn % 2 == 1 { v[bi + bn / 2] as f64 } else { (v[bi + bn / 2 - 1] as f64 + v[bi + bn / 2] as f64) / 2.0 };
                zs[i] = (self.zmin + m * self.zstep) as f32;
                sup[i] = bn as u8;
            }
        });
        // Lone votes must agree with their surroundings.
        let floor = Floor::new(&g, &support);
        let src = g.z.clone();
        let h = g.h;
        let lim = (g.cell * 6.0) as f32;
        g.z.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            let mut near = Vec::with_capacity(49);
            let mut all = Vec::with_capacity(49);
            for x in 0..w {
                let i = y * w + x;
                if src[i].is_nan() || support[i] >= 3 {
                    continue;
                }
                near.clear();
                all.clear();
                for yy in y.saturating_sub(3)..(y + 4).min(h) {
                    for xx in x.saturating_sub(3)..(x + 4).min(w) {
                        let j = yy * w + xx;
                        if j != i && !src[j].is_nan() {
                            all.push(src[j]);
                            if support[j] >= 2 {
                                near.push(src[j]);
                            }
                        }
                    }
                }
                let agree = |v: &[f32]| v.iter().filter(|v| (**v - src[i]).abs() < lim).count();
                // Along the edge of the survey only one pair may see the ground.
                // There, most of a well-filled neighbourhood has to agree.
                let ok = (near.len() >= 6 && agree(&near) * 4 >= near.len()) || (all.len() >= 36 && agree(&all) * 20 >= all.len() * 17 && src[i] > floor.at(x, y));
                if !ok {
                    row[x] = f32::NAN;
                }
            }
        });
        (g, lowest)
    }

    /// Points averaged per voxel: those seen by at least two pairs, and those
    /// that lie on the finished surface.
    pub fn cloud(&self, dsm: &Grid) -> Vec<([f64; 3], [u8; 3])> {
        let tol = dsm.cell * 2.0;
        let Some(v) = &self.vox else { return vec![] };
        v.par_iter()
            .flat_map_iter(|s| {
                let m = std::mem::take(&mut *s.lock().unwrap());
                m.into_iter().filter_map(move |(k, e)| {
                    let n = e.n as f64;
                    let base = self.unkey(k);
                    let p: [f64; 3] = std::array::from_fn(|a| base[a] + e.p[a] as f64 / n);
                    let on = || dsm.at(p[0], p[1]).is_some_and(|i| (dsm.z[i] as f64 - p[2]).abs() < tol);
                    (e.multi || on()).then(|| (p, std::array::from_fn(|a| (e.c[a] / e.n as u32) as u8)))
                })
            })
            .collect()
    }

    fn key(&self, p: &V3) -> u64 {
        let q = |v: f64| ((v / self.vcell).floor() as i64 + (1 << 20)) as u64 & 0x1f_ffff;
        q(p.x) << 42 | q(p.y) << 21 | q(p.z)
    }
    fn unkey(&self, k: u64) -> [f64; 3] {
        [42, 21, 0].map(|s| ((k >> s & 0x1f_ffff) as i64 - (1 << 20)) as f64 * self.vcell)
    }
}

impl Patch<'_> {
    #[inline]
    pub fn add(&mut self, p: V3, c: [u8; 3]) {
        let Some(i) = self.f.grid.at(p.x, p.y) else { return };
        let z = p.z as f32;
        let e = self.cells.entry(i as u32).or_insert((z, 0));
        let m = e.0;
        if e.1 == 0 || z > m + self.tol {
            *e = (z, 1);
        } else if z > m - self.tol {
            e.1 += 1;
            e.0 += (z - m) / e.1 as f32;
        }
        if self.f.vox.is_some() {
            let k = self.f.key(&p);
            self.vox[(k.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize].push((k, p, c));
        }
    }

    pub fn commit(self) {
        let f = self.f;
        let w = f.grid.w;
        let mut v: Vec<(u32, f32)> = self.cells.into_iter().map(|(i, e)| (i, e.0)).collect();
        v.sort_unstable_by_key(|x| x.0);
        let mut i = 0;
        while i < v.len() {
            let b = v[i].0 as usize / w / BAND;
            let mut band = f.bands[b].lock().unwrap();
            while i < v.len() && v[i].0 as usize / w / BAND == b {
                let c = v[i].0 as usize - b * BAND * w;
                let q = ((v[i].1 as f64 - f.zmin) / f.zstep).clamp(0.0, 65535.0) as u16;
                let n = band.0[c] as usize;
                // Past capacity, replace so that each vote is equally likely to stay.
                let slot = if n < K { n } else { (c.wrapping_mul(2654435761) ^ n.wrapping_mul(40503)) % (n + 1) };
                if slot < K {
                    band.1[c * K + slot] = q;
                }
                band.0[c] = band.0[c].saturating_add(1);
                i += 1;
            }
        }
        if let Some(vox) = &f.vox {
            for (s, pts) in vox.iter().zip(self.vox) {
                let mut m = s.lock().unwrap();
                for (k, p, c) in pts {
                    let b = f.unkey(k);
                    let e = m.entry(k).or_insert(Voxel { p: [0.0; 3], c: [0; 3], n: 0, pair: self.id, multi: false });
                    if e.n < u16::MAX {
                        for a in 0..3 {
                            e.p[a] += (p[a] - b[a]) as f32;
                            e.c[a] += c[a] as u32;
                        }
                        e.n += 1;
                        e.multi |= e.pair != self.id;
                    }
                }
            }
        }
    }
}

/// The lowest believable height, from cells that three or more pairs agree on.
/// It loosens with distance from them, for ground that falls away.
struct Floor {
    k: usize,
    w: usize,
    z: Vec<f32>,
}

impl Floor {
    fn new(g: &Grid, support: &[u8]) -> Self {
        let k = ((8.0 / g.cell).round() as usize).max(8);
        let (w, h) = (g.w.div_ceil(k), g.h.div_ceil(k));
        let mut z: Vec<f32> = (0..w * h)
            .into_par_iter()
            .map(|c| {
                let (cx, cy) = (c % w * k, c / w * k);
                let mut v: Vec<f32> = (cy..(cy + k).min(g.h))
                    .step_by(2)
                    .flat_map(|y| (cx..(cx + k).min(g.w)).step_by(2).map(move |x| y * g.w + x))
                    .filter(|&i| support[i] >= 3 && !g.z[i].is_nan())
                    .map(|i| g.z[i])
                    .collect();
                if v.len() < 20 {
                    return f32::INFINITY;
                }
                let m = v.len() / 20;
                *v.select_nth_unstable_by(m, f32::total_cmp).1 - 2.0
            })
            .collect();
        // Spread outwards, half a metre lower for each metre of distance.
        let drop = (0.5 * k as f64 * g.cell) as f32;
        for _ in 0..w.max(h) {
            let s = z.clone();
            let mut open = false;
            for y in 0..h {
                for x in 0..w {
                    let mut m = f32::INFINITY;
                    for v in y.saturating_sub(1)..(y + 2).min(h) {
                        for u in x.saturating_sub(1)..(x + 2).min(w) {
                            m = m.min(s[v * w + u]);
                        }
                    }
                    if s[y * w + x].is_infinite() {
                        z[y * w + x] = m - drop;
                        open |= m.is_infinite();
                    }
                }
            }
            if !open {
                break;
            }
        }
        z.iter_mut().filter(|v| v.is_infinite()).for_each(|v| *v = f32::NEG_INFINITY);
        Self { k, w, z }
    }
    fn at(&self, x: usize, y: usize) -> f32 {
        self.z[y / self.k * self.w + x / self.k]
    }
}

/// Running minimum or maximum over a square window, in constant time per cell.
fn extreme(src: &[f32], w: usize, h: usize, r: usize, max: bool) -> Vec<f32> {
    let line = |v: &[f32], out: &mut [f32]| {
        let n = v.len();
        let better = |a: f32, b: f32| if max { a >= b } else { a <= b };
        let mut q: std::collections::VecDeque<usize> = Default::default();
        for i in 0..n + r {
            if i < n {
                while q.back().is_some_and(|&j| better(v[i], v[j])) {
                    q.pop_back();
                }
                q.push_back(i);
            }
            if i >= r {
                let c = i - r;
                while q.front().is_some_and(|&j| j + r < c) {
                    q.pop_front();
                }
                out[c] = v[*q.front().unwrap()];
            }
        }
    };
    let mut a = vec![0f32; w * h];
    a.par_chunks_mut(w).zip(src.par_chunks(w)).for_each(|(o, s)| line(s, o));
    let mut t = transpose(&a, w, h);
    let mut b = vec![0f32; w * h];
    b.par_chunks_mut(h).zip(t.par_chunks(h)).for_each(|(o, s)| line(s, o));
    t = transpose(&b, h, w);
    t
}

fn transpose(a: &[f32], w: usize, h: usize) -> Vec<f32> {
    let mut o = vec![0f32; w * h];
    o.par_chunks_mut(h * 16).enumerate().for_each(|(k, c)| {
        for (i, col) in c.chunks_mut(h).enumerate() {
            let x = k * 16 + i;
            for y in 0..h {
                col[y] = a[y * w + x];
            }
        }
    });
    o
}

/// Median of the valid cells in a 3x3 or 5x5 window.
pub fn median(g: &mut Grid, r: usize) {
    let src = g.z.clone();
    let (w, h) = (g.w, g.h);
    g.z.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let mut v = [0f32; 25];
        for x in 0..w {
            if src[y * w + x].is_nan() {
                continue;
            }
            let mut n = 0;
            for yy in y.saturating_sub(r)..(y + r + 1).min(h) {
                for xx in x.saturating_sub(r)..(x + r + 1).min(w) {
                    let q = src[yy * w + xx];
                    if !q.is_nan() {
                        v[n] = q;
                        n += 1;
                    }
                }
            }
            row[x] = *v[..n].select_nth_unstable_by(n / 2, f32::total_cmp).1;
        }
    });
}

/// Fills gaps inside the surveyed area and clears stray cells outside it.
/// `reach` is how far, in metres, the area may extend across missing data.
pub fn fill_inside(g: &mut Grid, reach: f64) {
    let (w, h) = (g.w, g.h);
    let r = ((reach / g.cell).round() as usize).max(1);
    let have: Vec<f32> = g.z.iter().map(|v| if v.is_nan() { 0.0 } else { 1.0 }).collect();
    // Ignore isolated specks when deciding the outline.
    let dens = box_mean(&have, w, h, r);
    let solid: Vec<f32> = dens.iter().map(|d| if *d > 0.25 { 1.0 } else { 0.0 }).collect();
    let closed = extreme(&extreme(&solid, w, h, r, true), w, h, r, false);
    let mut inside: Vec<bool> = closed.iter().map(|v| *v > 0.5).collect();
    // Enclosed gaps of any size (lakes, mostly) count as inside.
    let mut out = vec![false; w * h];
    let mut st: Vec<usize> = (0..w).flat_map(|x| [x, (h - 1) * w + x]).chain((0..h).flat_map(|y| [y * w, y * w + w - 1])).collect();
    while let Some(p) = st.pop() {
        if out[p] || inside[p] {
            continue;
        }
        out[p] = true;
        let (x, y) = (p % w, p / w);
        if x > 0 { st.push(p - 1) }
        if x + 1 < w { st.push(p + 1) }
        if y > 0 { st.push(p - w) }
        if y + 1 < h { st.push(p + w) }
    }
    inside.par_iter_mut().zip(&out).for_each(|(i, o)| *i = !o);
    // Small separate pieces are noise.
    let mut label = vec![0u32; w * h];
    let mut size = vec![0usize];
    for s in 0..w * h {
        if !inside[s] || label[s] != 0 {
            continue;
        }
        let id = size.len() as u32;
        let mut n = 0;
        st.push(s);
        label[s] = id;
        while let Some(p) = st.pop() {
            n += 1;
            let (x, y) = (p % w, p / w);
            for q in [(x > 0).then(|| p - 1), (x + 1 < w).then(|| p + 1), (y > 0).then(|| p - w), (y + 1 < h).then(|| p + w)].into_iter().flatten() {
                if inside[q] && label[q] == 0 {
                    label[q] = id;
                    st.push(q);
                }
            }
        }
        size.push(n);
    }
    let big = size.iter().copied().max().unwrap_or(0);
    let keep: Vec<bool> = size.iter().map(|n| *n > 0 && *n * 40 >= big).collect();
    for i in 0..w * h {
        if !keep[label[i] as usize] {
            g.z[i] = f32::NAN;
        }
    }
    let mut z = std::mem::take(&mut g.z);
    push_pull(&mut z, w, h);
    z.par_iter_mut().zip(&label).for_each(|(v, l)| {
        if !keep[*l as usize] {
            *v = f32::NAN
        }
    });
    g.z = z;
}

fn box_mean(a: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let line = |v: &[f32], o: &mut [f32]| {
        let n = v.len();
        let mut s: f32 = v[..r.min(n)].iter().sum();
        for i in 0..n {
            if i + r < n { s += v[i + r] }
            if i > r { s -= v[i - r - 1] }
            o[i] = s / (2 * r + 1) as f32;
        }
    };
    let mut b = vec![0f32; w * h];
    b.par_chunks_mut(w).zip(a.par_chunks(w)).for_each(|(o, s)| line(s, o));
    let t = transpose(&b, w, h);
    let mut c = vec![0f32; w * h];
    c.par_chunks_mut(h).zip(t.par_chunks(h)).for_each(|(o, s)| line(s, o));
    transpose(&c, h, w)
}

/// Bare-earth model. Objects are what a progressively larger morphological
/// opening removes faster than the terrain slope allows; the gaps they leave
/// are interpolated. Under trees, recognised by their rough surface, much wider
/// objects are removed, and `lowest` helps to find the ground between them.
pub fn terrain(dsm: &Grid, lowest: &Grid, max_object: f64, max_wood: f64, slope: f64) -> Grid {
    let cell = dsm.cell.max(0.5);
    let k = (cell / dsm.cell).ceil().max(1.0) as usize;
    let cell = dsm.cell * k as f64;
    let (w, h) = (dsm.w.div_ceil(k), dsm.h.div_ceil(k));
    // Lowest decile per coarse cell: robust against single low outliers.
    let mut low = vec![f32::NAN; w * h];
    let mut rough = vec![0f32; w * h];
    low.par_chunks_mut(w).zip(rough.par_chunks_mut(w)).enumerate().for_each(|(y, (row, rough))| {
        let mut v = Vec::with_capacity(k * k * 2);
        for (x, o) in row.iter_mut().enumerate() {
            v.clear();
            for yy in y * k..((y + 1) * k).min(dsm.h) {
                for xx in x * k..((x + 1) * k).min(dsm.w) {
                    let z = dsm.z[yy * dsm.w + xx];
                    if !z.is_nan() {
                        v.push(z);
                    }
                }
            }
            if v.len() > 1 {
                let (a, b) = v.iter().fold((f32::MAX, f32::MIN), |a, z| (a.0.min(*z), a.1.max(*z)));
                rough[x] = ((b - a) as f64 > 0.8 * cell) as u8 as f32;
            }
            if !v.is_empty() {
                for yy in y * k..((y + 1) * k).min(dsm.h) {
                    v.extend(lowest.z[yy * dsm.w + x * k..yy * dsm.w + ((x + 1) * k).min(dsm.w)].iter().filter(|z| !z.is_nan()));
                }
                let m = v.len() / 10;
                *o = *v.select_nth_unstable_by(m, f32::total_cmp).1;
            }
        }
    });
    let mask: Vec<bool> = low.iter().map(|v| !v.is_nan()).collect();
    push_pull(&mut low, w, h);
    // Pits: noise far below everything around it.
    let closed = extreme(&extreme(&low, w, h, 2, true), w, h, 2, false);
    for i in 0..w * h {
        if closed[i] - low[i] > 1.0 {
            low[i] = closed[i];
        }
    }
    let mut ground: Vec<bool> = mask.clone();
    let mut last = low.clone();
    let mut r = 1usize;
    let cells = |m: f64| ((m / cell / 2.0).ceil() as usize).max(2);
    let rmax = cells(max_object);
    let wood: Vec<bool> = box_mean(&rough, w, h, cells(6.0)).iter().map(|v| *v > 0.3).collect();
    let rwood = if wood.iter().filter(|v| **v).count() * 200 > w * h { cells(max_wood) } else { rmax };
    loop {
        let open = extreme(&extreme(&last, w, h, r, false), w, h, r, true);
        let lim = (slope * r as f64 * cell).min(3.0) as f32 * 0.7 + 0.15;
        for i in 0..w * h {
            if last[i] - open[i] > lim && (r <= rmax || wood[i]) {
                ground[i] = false;
            }
        }
        last = open;
        if r >= rwood {
            break;
        }
        r = (r + r.div_ceil(3)).min(if r < rmax { rmax } else { rwood });
    }
    // Object edges are smeared; stay one cell away from them.
    let g2 = ground.clone();
    for y in 0..h {
        for x in 0..w {
            let edge = (y.saturating_sub(1)..(y + 2).min(h)).any(|v| (x.saturating_sub(1)..(x + 2).min(w)).any(|u| mask[v * w + u] && !g2[v * w + u]));
            ground[y * w + x] &= !edge;
        }
    }
    let mut z: Vec<f32> = (0..w * h).map(|i| if ground[i] { low[i] } else { f32::NAN }).collect();
    push_pull(&mut z, w, h);
    // Relax the filled parts towards a smooth surface.
    for _ in 0..60 {
        let s = z.clone();
        z.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            for x in 0..w {
                let i = y * w + x;
                if !ground[i] {
                    row[x] = 0.25 * (s[y * w + x.saturating_sub(1)] + s[y * w + (x + 1).min(w - 1)] + s[y.saturating_sub(1) * w + x] + s[(y + 1).min(h - 1) * w + x]);
                }
            }
        });
    }
    let coarse = Grid { w, h, cell, x0: dsm.x0, y0: dsm.y0, z };
    let mut out = dsm.clone();
    let near = (0.25 + slope * cell) as f32;
    out.z.par_iter_mut().enumerate().for_each(|(i, v)| {
        if v.is_nan() {
            return;
        }
        let (x, y) = dsm.center(i);
        let t = coarse.sample(x, y);
        // Keep surface detail where the surface is the ground.
        *v = if (*v - t).abs() < near { 0.5 * (*v + t) } else { t };
    });
    let (w, h) = (out.w, out.h);
    let nan: Vec<bool> = out.z.iter().map(|v| v.is_nan()).collect();
    push_pull(&mut out.z, w, h);
    let r = ((0.4 / out.cell) as usize).max(1);
    out.z = box_mean_edge(&out.z, w, h, r);
    out.z.par_iter_mut().zip(nan).for_each(|(v, n)| if n { *v = f32::NAN });
    out
}

/// Box mean that repeats edge values instead of fading to zero.
fn box_mean_edge(a: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    // Relative to a base level, to keep single precision accurate.
    let base = a[0];
    let shifted: Vec<f32> = a.iter().map(|v| v - base).collect();
    let one = box_mean(&vec![1.0; w * h], w, h, r);
    let mut m = box_mean(&shifted, w, h, r);
    m.par_iter_mut().zip(one).for_each(|(v, o)| *v = *v / o + base);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terrain_removes_buildings_and_keeps_slope() {
        let mut g = Grid::new([0.0, 0.0, 100.0, 100.0], 0.25);
        for i in 0..g.z.len() {
            let (x, y) = g.center(i);
            let house = (40.0..52.0).contains(&x) && (30.0..45.0).contains(&y);
            g.z[i] = (x * 0.1 + if house { 6.0 } else { 0.0 }) as f32;
        }
        let t = terrain(&g, &g, 18.0, 60.0, 0.15);
        for i in 0..t.z.len() {
            let (x, _) = t.center(i);
            if (3.0..97.0).contains(&x) {
                assert!((t.z[i] - x as f32 * 0.1).abs() < 0.35, "{} at {x}", t.z[i]);
            }
        }
    }

    #[test]
    fn fusion_prefers_consensus() {
        let f = Fusion::new(Grid::new([0.0, 0.0, 10.0, 10.0], 0.5), -10.0, 50.0, Some(0.5));
        for k in 0..6 {
            let mut p = f.patch(k);
            for i in 0..400 {
                let (x, y) = ((i % 20) as f64 * 0.5 + 0.25, (i / 20) as f64 * 0.5 + 0.25);
                p.add(V3::new(x, y, if k == 3 { 30.0 } else { 5.0 + 0.01 * k as f64 }), [9, 9, 9]);
            }
            p.commit();
        }
        let g = f.finish().0;
        assert!(g.z.iter().all(|z| (z - 5.02).abs() < 0.05), "{:?}", &g.z[..5]);
        assert_eq!(f.cloud(&g).len(), 400);
    }

    #[test]
    fn window_minimum() {
        let v: Vec<f32> = (0..100).map(|i| ((i * 37) % 100) as f32).collect();
        let m = extreme(&v, 10, 10, 2, false);
        for y in 0..10usize {
            for x in 0..10usize {
                let mut e = f32::MAX;
                for yy in y.saturating_sub(2)..(y + 3).min(10) {
                    for xx in x.saturating_sub(2)..(x + 3).min(10) {
                        e = e.min(v[yy * 10 + xx]);
                    }
                }
                assert_eq!(m[y * 10 + x], e);
            }
        }
    }
}
