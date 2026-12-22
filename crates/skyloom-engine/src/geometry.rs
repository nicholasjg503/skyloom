//! Camera model and two-view geometry.
use nalgebra::{Matrix2, Matrix2x3, Matrix3, SMatrix, SVector, Vector2, Vector3};
use serde::{Deserialize, Serialize};

pub type V2 = Vector2<f64>;
pub type V3 = Vector3<f64>;
pub type M3 = Matrix3<f64>;

/// Brown-Conrady lens. All values are relative to the long image side, with
/// the origin at the image centre.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Lens {
    pub width: usize,
    pub height: usize,
    /// f, cx, cy, k1, k2, p1, p2, k3
    pub p: [f64; 8],
}

impl Lens {
    pub fn long(&self) -> f64 {
        self.width.max(self.height) as f64
    }

    pub fn to_norm(&self, x: f64, y: f64) -> V2 {
        let l = self.long();
        V2::new((x - self.width as f64 / 2.0) / l, (y - self.height as f64 / 2.0) / l)
    }

    pub fn to_pixel(&self, n: V2) -> V2 {
        let l = self.long();
        V2::new(n.x * l + self.width as f64 / 2.0, n.y * l + self.height as f64 / 2.0)
    }

    /// Ideal image-plane point (x/z, y/z) to normalised image coordinates.
    #[inline]
    pub fn distort(&self, a: f64, b: f64) -> V2 {
        let [f, cx, cy, k1, k2, p1, p2, k3] = self.p;
        let r2 = a * a + b * b;
        let d = 1.0 + r2 * (k1 + r2 * (k2 + r2 * k3));
        V2::new(
            f * (a * d + 2.0 * p1 * a * b + p2 * (r2 + 2.0 * a * a)) + cx,
            f * (b * d + p1 * (r2 + 2.0 * b * b) + 2.0 * p2 * a * b) + cy,
        )
    }

    /// Derivative of `distort` by (a, b).
    pub fn distort_jac(&self, a: f64, b: f64) -> Matrix2<f64> {
        let [f, _, _, k1, k2, p1, p2, k3] = self.p;
        let r2 = a * a + b * b;
        let d = 1.0 + r2 * (k1 + r2 * (k2 + r2 * k3));
        let g = 2.0 * (k1 + r2 * (2.0 * k2 + r2 * 3.0 * k3)); // dd/da = g*a
        Matrix2::new(
            f * (d + a * a * g + 2.0 * p1 * b + 6.0 * p2 * a),
            f * (a * b * g + 2.0 * p1 * a + 2.0 * p2 * b),
            f * (a * b * g + 2.0 * p1 * a + 2.0 * p2 * b),
            f * (d + b * b * g + 6.0 * p1 * b + 2.0 * p2 * a),
        )
    }

    /// Inverse of `distort`.
    pub fn undistort(&self, n: V2) -> V2 {
        let mut u = V2::new((n.x - self.p[1]) / self.p[0], (n.y - self.p[2]) / self.p[0]);
        for _ in 0..8 {
            let e = self.distort(u.x, u.y) - n;
            let Some(i) = self.distort_jac(u.x, u.y).try_inverse() else { break };
            let s = i * e;
            u -= s;
            if s.norm_squared() < 1e-20 {
                break;
            }
        }
        u
    }

    /// Radius (squared, in x/z units) up to which the model is trustworthy:
    /// it must cover the image corners, and distortion must still be monotonic.
    pub fn valid_r2(&self) -> f64 {
        let c = [(0.0, 0.0), (self.width as f64, 0.0), (0.0, self.height as f64), (self.width as f64, self.height as f64)];
        c.iter().map(|&(x, y)| self.undistort(self.to_norm(x, y)).norm_squared()).fold(0.0, f64::max).min(16.0) * 1.03
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Pose {
    /// World to camera; x_cam = r * (x - c). Camera looks along +z, y down.
    pub r: M3,
    pub c: V3,
}

impl Pose {
    #[inline]
    pub fn cam(&self, x: &V3) -> V3 {
        self.r * (x - self.c)
    }
    pub fn project(&self, l: &Lens, x: &V3) -> Option<V2> {
        let p = self.cam(x);
        (p.z > 1e-6).then(|| l.distort(p.x / p.z, p.y / p.z))
    }
}

pub fn skew(v: &V3) -> M3 {
    M3::new(0.0, -v.z, v.y, v.z, 0.0, -v.x, -v.y, v.x, 0.0)
}

pub fn exp(w: &V3) -> M3 {
    nalgebra::Rotation3::new(*w).into_inner()
}

pub fn log(r: &M3) -> V3 {
    nalgebra::Rotation3::from_matrix_unchecked(*r).scaled_axis()
}

pub fn orthonormal(m: &M3) -> M3 {
    let s = m.svd(true, true);
    let (u, vt) = (s.u.unwrap(), s.v_t.unwrap());
    let d = (u * vt).determinant().signum();
    u * M3::from_diagonal(&V3::new(1.0, 1.0, d)) * vt
}

pub fn dproj(p: &V3) -> Matrix2x3<f64> {
    let z = 1.0 / p.z;
    Matrix2x3::new(z, 0.0, -p.x * z * z, 0.0, z, -p.y * z * z)
}

/// Least-squares intersection of rays given as (origin, unit direction).
pub fn intersect(rays: &[(V3, V3)]) -> Option<V3> {
    let (mut a, mut b) = (M3::zeros(), V3::zeros());
    for (c, d) in rays {
        let m = M3::identity() - d * d.transpose();
        a += m;
        b += m * c;
    }
    a.cholesky().map(|c| c.solve(&b))
}

/// Small deterministic generator, so results are repeatable.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n
    }
    pub fn pick<const K: usize>(&mut self, n: usize) -> [usize; K] {
        let mut o = [usize::MAX; K];
        for i in 0..K {
            loop {
                let v = self.below(n);
                if !o[..i].contains(&v) {
                    o[i] = v;
                    break;
                }
            }
        }
        o
    }
}

// Monomials of degree <= 3 in (x, y, z): ten cubics, then the quotient basis.
const MONO: [[usize; 3]; 20] = [
    [3, 0, 0], [2, 1, 0], [2, 0, 1], [1, 2, 0], [1, 1, 1], [1, 0, 2], [0, 3, 0], [0, 2, 1], [0, 1, 2], [0, 0, 3],
    [2, 0, 0], [1, 1, 0], [1, 0, 1], [0, 2, 0], [0, 1, 1], [0, 0, 2], [1, 0, 0], [0, 1, 0], [0, 0, 1], [0, 0, 0],
];

fn mono_table() -> &'static [[usize; 20]; 20] {
    static T: std::sync::OnceLock<[[usize; 20]; 20]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = [[usize::MAX; 20]; 20];
        for i in 0..20 {
            for j in 0..20 {
                let m = [MONO[i][0] + MONO[j][0], MONO[i][1] + MONO[j][1], MONO[i][2] + MONO[j][2]];
                if let Some(k) = MONO.iter().position(|q| *q == m) {
                    t[i][j] = k;
                }
            }
        }
        t
    })
}

type Poly = [f64; 20];

fn mul(a: &Poly, b: &Poly) -> Poly {
    let t = mono_table();
    let mut o = [0.0; 20];
    for i in 0..20 {
        if a[i] == 0.0 {
            continue;
        }
        for j in 0..20 {
            if t[i][j] != usize::MAX {
                o[t[i][j]] += a[i] * b[j];
            }
        }
    }
    o
}

/// Essential matrices consistent with five correspondences (x2' E x1 = 0).
/// The cubic constraints are reduced to a 10x10 eigenvalue problem.
pub fn five_point(p1: &[V2; 5], p2: &[V2; 5]) -> Vec<M3> {
    let mut q = SMatrix::<f64, 9, 9>::zeros();
    for i in 0..5 {
        let (a, b) = (p1[i], p2[i]);
        let row = [b.x * a.x, b.x * a.y, b.x, b.y * a.x, b.y * a.y, b.y, a.x, a.y, 1.0];
        for r in 0..9 {
            for c in 0..9 {
                q[(r, c)] += row[r] * row[c];
            }
        }
    }
    let eig = q.symmetric_eigen();
    let mut order: Vec<usize> = (0..9).collect();
    order.sort_by(|&a, &b| eig.eigenvalues[a].total_cmp(&eig.eigenvalues[b]));
    let basis: Vec<SVector<f64, 9>> = order[..4].iter().map(|&i| eig.eigenvectors.column(i).into_owned()).collect();
    // E as polynomials: basis[0]*x + basis[1]*y + basis[2]*z + basis[3]
    let mut e = [[[0.0; 20]; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            for (k, m) in [(0, 16), (1, 17), (2, 18), (3, 19)] {
                e[r][c][m] = basis[k][r * 3 + c];
            }
        }
    }
    let add = |a: &Poly, b: &Poly, s: f64| -> Poly { std::array::from_fn(|i| a[i] + s * b[i]) };
    let mut m = SMatrix::<f64, 10, 20>::zeros();
    let mut det = [0.0; 20];
    for (i, s) in [(0, 1.0), (1, 1.0), (2, 1.0)] {
        let (j, k) = ((i + 1) % 3, (i + 2) % 3);
        let minor = add(&mul(&e[1][j], &e[2][k]), &mul(&e[1][k], &e[2][j]), -1.0);
        det = add(&det, &mul(&e[0][i], &minor), s);
    }
    let mut eet = [[[0.0; 20]; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            for k in 0..3 {
                eet[r][c] = add(&eet[r][c], &mul(&e[r][k], &e[c][k]), 1.0);
            }
        }
    }
    let tr = add(&add(&eet[0][0], &eet[1][1], 1.0), &eet[2][2], 1.0);
    let mut row = 0;
    let mut put = |p: &Poly| {
        for i in 0..20 {
            m[(row, i)] = p[i];
        }
        row += 1;
    };
    put(&det);
    for r in 0..3 {
        for c in 0..3 {
            let mut v = [0.0; 20];
            for k in 0..3 {
                v = add(&v, &mul(&eet[r][k], &e[k][c]), 2.0);
            }
            put(&add(&v, &mul(&tr, &e[r][c]), -1.0));
        }
    }
    let a: SMatrix<f64, 10, 10> = m.fixed_view::<10, 10>(0, 0).into_owned();
    let b: SMatrix<f64, 10, 10> = m.fixed_view::<10, 10>(0, 10).into_owned();
    let Some(s) = a.lu().solve(&b) else { return vec![] };
    let mut act = SMatrix::<f64, 10, 10>::zeros();
    for r in 0..6 {
        act.set_row(r, &(-s.row(r)));
    }
    act[(6, 0)] = 1.0;
    act[(7, 1)] = 1.0;
    act[(8, 2)] = 1.0;
    act[(9, 6)] = 1.0;
    let Some(schur) = nalgebra::linalg::Schur::try_new(act, 1e-12, 200) else { return vec![] };
    let mut out = vec![];
    for l in schur.complex_eigenvalues().iter() {
        if l.im.abs() > 1e-6 * (1.0 + l.re.abs()) {
            continue;
        }
        // One step of inverse iteration recovers the eigenvector.
        let sh = act - SMatrix::<f64, 10, 10>::identity() * (l.re + 1e-9 * (1.0 + l.re.abs()));
        let lu = sh.lu();
        let mut v = SVector::<f64, 10>::from_element(1.0);
        for _ in 0..2 {
            let Some(n) = lu.solve(&v) else { break };
            v = n / n.amax().max(1e-300);
        }
        if v[9].abs() < 1e-12 {
            continue;
        }
        let (x, y, z) = (v[6] / v[9], v[7] / v[9], v[8] / v[9]);
        let c = basis[0] * x + basis[1] * y + basis[2] * z + basis[3];
        let em = M3::new(c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8]);
        let n = em.norm();
        if n.is_finite() && n > 1e-12 {
            out.push(em / n);
        }
    }
    out
}

#[inline]
pub fn sampson2(e: &M3, a: &V2, b: &V2) -> f64 {
    let ea = e * V3::new(a.x, a.y, 1.0);
    let eb = e.tr_mul(&V3::new(b.x, b.y, 1.0));
    let n = b.x * ea.x + b.y * ea.y + ea.z;
    n * n / (ea.x * ea.x + ea.y * ea.y + eb.x * eb.x + eb.y * eb.y).max(1e-300)
}

#[derive(Clone, Debug)]
pub struct Relative {
    /// x2 = r * x1 + t, |t| = 1
    pub r: M3,
    pub t: V3,
    pub inliers: Vec<usize>,
}

fn triangulate2(r: &M3, t: &V3, a: &V2, b: &V2) -> (f64, f64) {
    // Depths minimising |z1 * r*a + t - z2 * b|.
    let ra = r * V3::new(a.x, a.y, 1.0);
    let vb = V3::new(b.x, b.y, 1.0);
    let (aa, bb, ab) = (ra.dot(&ra), vb.dot(&vb), ra.dot(&vb));
    let (at, bt) = (ra.dot(t), vb.dot(t));
    let d = aa * bb - ab * ab;
    ((-at * bb + bt * ab) / d, (aa * bt - ab * at) / d)
}

/// Robust relative pose of two calibrated views. `thr` is in image-plane units.
pub fn relative_pose(a: &[V2], b: &[V2], thr: f64, iters: usize, seed: u64) -> Option<Relative> {
    let n = a.len();
    if n < 12 {
        return None;
    }
    let t2 = thr * thr;
    let score = |e: &M3| -> f64 { (0..n).map(|i| (1.0 - sampson2(e, &a[i], &b[i]) / t2).max(0.0)).sum() };
    let mut rng = Rng(seed | 1);
    let mut best: Vec<(f64, M3)> = vec![];
    let mut need = iters;
    let mut it = 0;
    while it < need {
        it += 1;
        let s = rng.pick::<5>(n);
        for e in five_point(&s.map(|i| a[i]), &s.map(|i| b[i])) {
            let sc = score(&e);
            if best.len() < 6 || sc > best.last().unwrap().0 {
                best.push((sc, e));
                best.sort_by(|p, q| q.0.total_cmp(&p.0));
                best.truncate(6);
                let w = (best[0].0 / n as f64).clamp(0.05, 0.999);
                need = need.min(((1e-4f64).ln() / (1.0 - w.powi(5)).ln()).ceil() as usize + 40);
            }
        }
    }
    // Nearly planar ground admits a false second solution, so refine several
    // candidates on all points before choosing.
    let mut top: Option<(f64, Relative)> = None;
    for (_, e) in best {
        let Some((r, t)) = decompose(&e, a, b, t2) else { continue };
        let (r, t) = refine(r, t, a, b, t2);
        let e = skew(&t) * r;
        let sc = score(&e);
        if top.as_ref().is_none_or(|p| sc > p.0) {
            let inliers = (0..n)
                .filter(|&i| {
                    sampson2(&e, &a[i], &b[i]) < t2 && {
                        let (z1, z2) = triangulate2(&r, &t, &a[i], &b[i]);
                        z1 > 0.0 && z2 > 0.0
                    }
                })
                .collect();
            top = Some((sc, Relative { r, t, inliers }));
        }
    }
    top.map(|t| t.1)
}

fn decompose(e: &M3, a: &[V2], b: &[V2], t2: f64) -> Option<(M3, V3)> {
    let s = e.svd(true, true);
    let (mut u, mut vt) = (s.u?, s.v_t?);
    if u.determinant() < 0.0 {
        u = -u;
    }
    if vt.determinant() < 0.0 {
        vt = -vt;
    }
    let w = M3::new(0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0);
    let t: V3 = u.column(2).into_owned();
    let idx: Vec<usize> = (0..a.len()).filter(|&i| sampson2(e, &a[i], &b[i]) < t2).take(150).collect();
    [(u * w * vt, t), (u * w * vt, -t), (u * w.transpose() * vt, t), (u * w.transpose() * vt, -t)]
        .into_iter()
        .map(|(r, t)| {
            let k = idx
                .iter()
                .filter(|&&i| {
                    let (z1, z2) = triangulate2(&r, &t, &a[i], &b[i]);
                    z1 > 0.0 && z2 > 0.0
                })
                .count();
            (k, r, t)
        })
        .max_by_key(|x| x.0)
        .filter(|x| x.0 * 2 > idx.len())
        .map(|x| (x.1, x.2))
}

/// Gauss-Newton on the Sampson error over rotation and translation direction.
fn refine(mut r: M3, mut t: V3, a: &[V2], b: &[V2], t2: f64) -> (M3, V3) {
    let resid = |r: &M3, t: &V3, i: usize| -> f64 {
        let e = skew(t) * r;
        let ea = e * V3::new(a[i].x, a[i].y, 1.0);
        let eb = e.tr_mul(&V3::new(b[i].x, b[i].y, 1.0));
        let n = b[i].x * ea.x + b[i].y * ea.y + ea.z;
        n / (ea.x * ea.x + ea.y * ea.y + eb.x * eb.x + eb.y * eb.y).max(1e-300).sqrt()
    };
    let step = a.len().div_ceil(600);
    let cost = |r: &M3, t: &V3| -> f64 {
        (0..a.len()).step_by(step).map(|i| (resid(r, t, i).powi(2) / t2).min(1.0)).sum()
    };
    let mut c0 = cost(&r, &t);
    for _ in 0..6 {
        let u = if t.x.abs() < 0.9 { t.cross(&V3::x()) } else { t.cross(&V3::y()) }.normalize();
        let v = t.cross(&u);
        let mv = |d: &SVector<f64, 5>| (exp(&V3::new(d[0], d[1], d[2])) * r, (t + u * d[3] + v * d[4]).normalize());
        let h = 1e-6;
        let moved: Vec<(M3, V3)> = (0..5)
            .map(|k| {
                let mut d = SVector::<f64, 5>::zeros();
                d[k] = h;
                mv(&d)
            })
            .collect();
        let (mut jj, mut jr) = (SMatrix::<f64, 5, 5>::zeros(), SVector::<f64, 5>::zeros());
        for i in (0..a.len()).step_by(step) {
            let e = resid(&r, &t, i);
            if e * e > t2 {
                continue;
            }
            let w = (1.0 - e * e / t2).powi(2);
            let j = SVector::<f64, 5>::from_fn(|k, _| (resid(&moved[k].0, &moved[k].1, i) - e) / h);
            jj += w * j * j.transpose();
            jr += w * e * j;
        }
        for k in 0..5 {
            jj[(k, k)] *= 1.0 + 1e-6;
        }
        let Some(ch) = jj.cholesky() else { break };
        let (nr, nt) = mv(&-ch.solve(&jr));
        let c1 = cost(&nr, &nt);
        if !(c1 < c0) {
            break;
        }
        let done = c0 - c1 < 1e-6 * c0;
        (r, t, c0) = (nr, nt, c1);
        if done {
            break;
        }
    }
    (orthonormal(&r), t)
}

/// Homography from >= 4 weighted correspondences (normalised coordinates).
pub fn homography(a: &[V2], b: &[V2]) -> Option<M3> {
    let mut m = SMatrix::<f64, 9, 9>::zeros();
    for (p, q) in a.iter().zip(b) {
        for r in [
            [-p.x, -p.y, -1.0, 0.0, 0.0, 0.0, q.x * p.x, q.x * p.y, q.x],
            [0.0, 0.0, 0.0, -p.x, -p.y, -1.0, q.y * p.x, q.y * p.y, q.y],
        ] {
            let v = SVector::<f64, 9>::from_row_slice(&r);
            m += v * v.transpose();
        }
    }
    let e = m.symmetric_eigen();
    let i = e.eigenvalues.imin();
    let v = e.eigenvectors.column(i);
    let h = M3::new(v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8]);
    h.iter().all(|x| x.is_finite()).then_some(h)
}

pub fn apply_h(h: &M3, p: &V2) -> V2 {
    let q = h * V3::new(p.x, p.y, 1.0);
    let z = if q.z.abs() < 1e-12 { 1e-12 } else { q.z };
    V2::new(q.x / z, q.y / z)
}

/// Robust homography with a generous threshold: the dominant ground plane.
pub fn ground_homography(a: &[V2], b: &[V2], thr: f64, seed: u64) -> Option<(M3, Vec<usize>)> {
    let n = a.len();
    if n < 8 {
        return None;
    }
    let mut rng = Rng(seed | 1);
    let mut best = (0.0, M3::identity());
    for _ in 0..300 {
        let s = rng.pick::<4>(n);
        let Some(h) = homography(&s.map(|i| a[i]), &s.map(|i| b[i])) else { continue };
        let sc: f64 = (0..n).map(|i| (1.0 - (apply_h(&h, &a[i]) - b[i]).norm_squared() / (thr * thr)).max(0.0)).sum();
        if sc > best.0 {
            best = (sc, h);
        }
    }
    let mut h = best.1;
    let mut inl = vec![];
    for _ in 0..3 {
        inl = (0..n).filter(|&i| (apply_h(&h, &a[i]) - b[i]).norm() < thr).collect();
        if inl.len() < 8 {
            return None;
        }
        let (p, q): (Vec<V2>, Vec<V2>) = inl.iter().map(|&i| (a[i], b[i])).unzip();
        h = homography(&p, &q)?;
    }
    Some((h, inl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lens_round_trip() {
        let l = Lens { width: 4000, height: 3000, p: [0.8, 0.003, -0.002, -0.12, 0.09, 0.001, -0.0007, -0.02] };
        for (x, y) in [(10.0, 20.0), (2000.0, 1500.0), (3990.0, 2980.0)] {
            let n = l.to_norm(x, y);
            let u = l.undistort(n);
            assert!((l.distort(u.x, u.y) - n).norm() < 1e-10);
            let j = l.distort_jac(u.x, u.y);
            let h = 1e-6;
            let num = (l.distort(u.x + h, u.y) - l.distort(u.x - h, u.y)) / (2.0 * h);
            assert!((num - j.column(0)).norm() < 1e-6);
            let num = (l.distort(u.x, u.y + h) - l.distort(u.x, u.y - h)) / (2.0 * h);
            assert!((num - j.column(1)).norm() < 1e-6);
        }
    }

    #[test]
    fn recovers_relative_pose_with_outliers() {
        let r = exp(&V3::new(0.05, -0.1, 0.8));
        let t = V3::new(1.0, 0.3, -0.05).normalize();
        let mut g = Rng(77);
        let mut u = || (g.next() >> 12) as f64 / (1u64 << 52) as f64;
        let (mut a, mut b) = (vec![], vec![]);
        for i in 0..300 {
            let x = V3::new(u() * 4.0 - 2.0, u() * 4.0 - 2.0, 4.5 + u() * 0.8);
            let y = r * x + t;
            a.push(V2::new(x.x / x.z, x.y / x.z));
            b.push(if i % 4 == 0 { V2::new(u() - 0.5, u() - 0.5) } else { V2::new(y.x / y.z + (u() - 0.5) * 4e-4, y.y / y.z + (u() - 0.5) * 4e-4) });
        }
        let m = relative_pose(&a, &b, 1e-3, 500, 3).unwrap();
        assert!(log(&(m.r.transpose() * r)).norm() < 2e-3, "{}", log(&(m.r.transpose() * r)).norm());
        assert!(m.t.dot(&t) > 0.9999, "{}", m.t.dot(&t));
        assert!(m.inliers.len() >= 220);
    }
}
