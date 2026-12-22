//! Sparse bundle adjustment: Levenberg-Marquardt with a Schur complement on
//! the points. Block rows are built in parallel without locks.
use crate::geometry::*;
use nalgebra::{Matrix2, SMatrix, SVector};
use rayon::prelude::*;

pub const NL: usize = 8;
type M6 = SMatrix<f64, 6, 6>;
type M63 = SMatrix<f64, 6, 3>;
type ML3 = SMatrix<f64, NL, 3>;
type ML6 = SMatrix<f64, NL, 6>;
type MLL = SMatrix<f64, NL, NL>;
type V6 = SVector<f64, 6>;
type VL = SVector<f64, NL>;

#[derive(Clone, Copy)]
pub struct Obs {
    pub cam: u32,
    pub pt: u32,
    /// Normalised image coordinates.
    pub uv: V2,
    /// Multiplies the residual.
    pub w: f64,
}

pub struct Problem<'a> {
    pub poses: &'a mut [Pose],
    pub lenses: &'a mut [Lens],
    pub group: &'a [usize],
    pub pts: &'a mut [V3],
    /// Sorted by point.
    pub obs: &'a [Obs],
    /// Measured position and standard deviation per axis.
    pub cam_prior: &'a [Option<(V3, V3)>],
    pub pt_prior: &'a [(u32, V3, V3)],
    pub lens_prior: &'a [([f64; NL], [f64; NL])],
    pub free: [bool; NL],
    /// Expected measurement noise in normalised units.
    pub sigma: f64,
    pub huber: f64,
}

struct Lin {
    e: V2,
    jc: SMatrix<f64, 2, 6>,
    jl: SMatrix<f64, 2, NL>,
    jp: SMatrix<f64, 2, 3>,
}

impl Problem<'_> {
    fn residual(&self, o: &Obs) -> Option<V2> {
        let c = o.cam as usize;
        let l = &self.lenses[self.group[c]];
        self.poses[c].project(l, &self.pts[o.pt as usize]).map(|p| (p - o.uv) * (o.w / self.sigma))
    }

    fn cost(&self) -> f64 {
        let k = self.huber;
        let a: f64 = self
            .obs
            .par_iter()
            .with_min_len(4096)
            .map(|o| match self.residual(o) {
                Some(e) => {
                    let n = e.norm();
                    if n <= k {
                        n * n
                    } else {
                        2.0 * k * n - k * k
                    }
                }
                None => 2.0 * k * 1e4,
            })
            .sum();
        a + self.prior_cost()
    }

    fn prior_cost(&self) -> f64 {
        let mut s = 0.0;
        for (p, g) in self.poses.iter().zip(self.cam_prior) {
            if let Some((g, sd)) = g {
                let e = (p.c - g).component_div(sd);
                s += e.iter().map(|v| cauchy(*v).0).sum::<f64>();
            }
        }
        for (i, g, sd) in self.pt_prior {
            s += (self.pts[*i as usize] - g).component_div(sd).norm_squared();
        }
        for (l, (m, sd)) in self.lenses.iter().zip(self.lens_prior) {
            for k in 0..NL {
                if self.free[k] {
                    s += ((l.p[k] - m[k]) / sd[k]).powi(2);
                }
            }
        }
        s
    }

    fn linearise(&self, o: &Obs) -> Option<Lin> {
        let c = o.cam as usize;
        let l = &self.lenses[self.group[c]];
        let ps = &self.poses[c];
        let q = ps.cam(&self.pts[o.pt as usize]);
        if q.z <= 1e-6 {
            return None;
        }
        let (a, b) = (q.x / q.z, q.y / q.z);
        let [f, _, _, k1, k2, p1, p2, k3] = l.p;
        let uv = l.distort(a, b);
        let mut e = (uv - o.uv) * (o.w / self.sigma);
        let n = e.norm();
        let s = if n > self.huber { (self.huber / n).sqrt() } else { 1.0 };
        e *= s;
        let s = s * o.w / self.sigma;
        let jab: Matrix2<f64> = l.distort_jac(a, b);
        let jq = jab * dproj(&q) * s;
        let mut jc = SMatrix::<f64, 2, 6>::zeros();
        jc.fixed_view_mut::<2, 3>(0, 0).copy_from(&(jq * -skew(&q)));
        let jp = jq * ps.r;
        jc.fixed_view_mut::<2, 3>(0, 3).copy_from(&-jp);
        let r2 = a * a + b * b;
        let d = 1.0 + r2 * (k1 + r2 * (k2 + r2 * k3));
        let mut jl = SMatrix::<f64, 2, NL>::zeros();
        let cols = [
            V2::new(a * d + 2.0 * p1 * a * b + p2 * (r2 + 2.0 * a * a), b * d + p1 * (r2 + 2.0 * b * b) + 2.0 * p2 * a * b),
            V2::new(1.0, 0.0),
            V2::new(0.0, 1.0),
            V2::new(a, b) * (f * r2),
            V2::new(a, b) * (f * r2 * r2),
            V2::new(2.0 * a * b, r2 + 2.0 * b * b) * f,
            V2::new(r2 + 2.0 * a * a, 2.0 * a * b) * f,
            V2::new(a, b) * (f * r2 * r2 * r2),
        ];
        for k in 0..NL {
            if self.free[k] {
                jl.set_column(k, &(cols[k] * s));
            }
        }
        Some(Lin { e, jc, jl, jp })
    }

    /// Runs up to `iters` accepted steps; returns the final cost per observation.
    pub fn solve(&mut self, iters: usize) -> f64 {
        let (nc, np, ng) = (self.poses.len(), self.pts.len(), self.lenses.len());
        let mut start = vec![0usize; np + 1];
        for o in self.obs {
            start[o.pt as usize + 1] += 1;
        }
        for i in 0..np {
            start[i + 1] += start[i];
        }
        let mut by_cam: Vec<Vec<u32>> = vec![vec![]; nc];
        for (i, o) in self.obs.iter().enumerate() {
            by_cam[o.cam as usize].push(i as u32);
        }
        let mut lambda = 1e-4;
        let mut cost = self.cost();
        let mut done = 0;
        let mut fails = 0;
        while done < iters && fails < 8 {
            let lin: Vec<Option<Lin>> = self.obs.par_iter().with_min_len(1024).map(|o| self.linearise(o)).collect();
            let mut extra: Vec<Option<(V3, V3)>> = vec![None; np];
            for (i, g, sd) in self.pt_prior {
                extra[*i as usize] = Some((*g, *sd));
            }
            // Per point: normal block, gradient, coupling to each lens group.
            struct Pt {
                v: M3,
                g: V3,
                l: Vec<(usize, ML3)>,
            }
            let pts: Vec<Pt> = (0..np)
                .into_par_iter()
                .with_min_len(512)
                .map(|p| {
                    let (mut v, mut g) = (M3::zeros(), V3::zeros());
                    let mut l: Vec<(usize, ML3)> = Vec::with_capacity(1);
                    for i in start[p]..start[p + 1] {
                        let Some(q) = &lin[i] else { continue };
                        v += q.jp.tr_mul(&q.jp);
                        g += q.jp.tr_mul(&q.e);
                        let k = self.group[self.obs[i].cam as usize];
                        let h = q.jl.tr_mul(&q.jp);
                        match l.iter_mut().find(|x| x.0 == k) {
                            Some(x) => x.1 += h,
                            None => l.push((k, h)),
                        }
                    }
                    if let Some((m, sd)) = extra[p] {
                        for a in 0..3 {
                            let w = 1.0 / (sd[a] * sd[a]);
                            v[(a, a)] += w;
                            g[a] += w * (self.pts[p][a] - m[a]);
                        }
                    }
                    Pt { v, g, l }
                })
                .collect();

            loop {
                let vinv: Vec<M3> = pts
                    .par_iter()
                    .with_min_len(1024)
                    .map(|p| {
                        let mut v = p.v;
                        for a in 0..3 {
                            v[(a, a)] += lambda * v[(a, a)] + 1e-12;
                        }
                        v.try_inverse().unwrap_or_else(M3::zeros)
                    })
                    .collect();
                struct Col {
                    diag: M6,
                    off: Vec<(usize, M6)>,
                    lens: Vec<(usize, ML6)>,
                    rhs: V6,
                }
                let cols: Vec<Col> = (0..nc)
                    .into_par_iter()
                    .map_init(
                        || vec![u32::MAX; nc],
                        |slot, i| {
                            let mut u = M6::zeros();
                            let mut g = V6::zeros();
                            let gi = self.group[i];
                            let mut lens: Vec<(usize, ML6)> = vec![(gi, ML6::zeros())];
                            let mut off: Vec<(usize, M6)> = Vec::with_capacity(48);
                            let mut acc = M6::zeros();
                            for &oi in &by_cam[i] {
                                let Some(q) = &lin[oi as usize] else { continue };
                                u += q.jc.tr_mul(&q.jc);
                                g += q.jc.tr_mul(&q.e);
                                lens[0].1 += q.jl.tr_mul(&q.jc);
                                let p = self.obs[oi as usize].pt as usize;
                                let w: M63 = q.jc.tr_mul(&q.jp);
                                let y: M63 = w * vinv[p];
                                g -= y * pts[p].g;
                                for (k, h) in &pts[p].l {
                                    let b: ML6 = h * y.transpose();
                                    match lens.iter_mut().find(|x| x.0 == *k) {
                                        Some(x) => x.1 -= b,
                                        None => lens.push((*k, -b)),
                                    }
                                }
                                for j in start[p]..start[p + 1] {
                                    let c = self.obs[j].cam as usize;
                                    if c < i {
                                        continue;
                                    }
                                    let Some(r) = &lin[j] else { continue };
                                    // (Jc_j' Jp_j) y' with the 2-vector product first.
                                    let t: SMatrix<f64, 2, 6> = r.jp * y.transpose();
                                    let b: M6 = r.jc.tr_mul(&t);
                                    if c == i {
                                        acc += b;
                                        continue;
                                    }
                                    if slot[c] == u32::MAX {
                                        slot[c] = off.len() as u32;
                                        off.push((c, M6::zeros()));
                                    }
                                    off[slot[c] as usize].1 -= b;
                                }
                            }
                            for (c, _) in &off {
                                slot[*c] = u32::MAX;
                            }
                            if let Some((m, sd)) = &self.cam_prior[i] {
                                for a in 0..3 {
                                    let e = (self.poses[i].c[a] - m[a]) / sd[a];
                                    let w = cauchy(e).1 / (sd[a] * sd[a]);
                                    u[(3 + a, 3 + a)] += w;
                                    g[3 + a] += w * (self.poses[i].c[a] - m[a]);
                                }
                            }
                            for a in 0..6 {
                                u[(a, a)] += lambda * u[(a, a)] + 1e-9;
                            }
                            Col { diag: u - acc, off, lens, rhs: -g }
                        },
                    )
                    .collect();
                // Lens-lens block.
                let nl = ng * NL;
                let (mut sll, mut rl) = self
                    .obs
                    .par_chunks(8192)
                    .zip(lin.par_chunks(8192))
                    .map(|(os, ls)| {
                        let mut u = vec![MLL::zeros(); ng];
                        let mut g = vec![VL::zeros(); ng];
                        for (o, q) in os.iter().zip(ls) {
                            let Some(q) = q else { continue };
                            let k = self.group[o.cam as usize];
                            u[k] += q.jl.tr_mul(&q.jl);
                            g[k] += q.jl.tr_mul(&q.e);
                        }
                        (u, g)
                    })
                    .reduce(
                        || (vec![MLL::zeros(); ng], vec![VL::zeros(); ng]),
                        |mut a, b| {
                            for k in 0..ng {
                                a.0[k] += b.0[k];
                                a.1[k] += b.1[k];
                            }
                            a
                        },
                    );
                for k in 0..ng {
                    let (m, sd) = &self.lens_prior[k];
                    for a in 0..NL {
                        if self.free[a] {
                            let w = 1.0 / (sd[a] * sd[a]);
                            sll[k][(a, a)] += w;
                            rl[k][a] += w * (self.lenses[k].p[a] - m[a]);
                        } else {
                            sll[k][(a, a)] = 1.0;
                        }
                        sll[k][(a, a)] *= 1.0 + lambda;
                    }
                }
                let (cl, gl) = (0..np)
                    .into_par_iter()
                    .fold(
                        || (vec![MLL::zeros(); ng * ng], vec![VL::zeros(); ng]),
                        |mut acc, p| {
                            for (ka, ha) in &pts[p].l {
                                let y = ha * vinv[p];
                                acc.1[*ka] += y * pts[p].g;
                                for (kb, hb) in &pts[p].l {
                                    acc.0[ka * ng + kb] += y * hb.transpose();
                                }
                            }
                            acc
                        },
                    )
                    .reduce(
                        || (vec![MLL::zeros(); ng * ng], vec![VL::zeros(); ng]),
                        |mut a, b| {
                            for (x, y) in a.0.iter_mut().zip(b.0) {
                                *x += y;
                            }
                            for (x, y) in a.1.iter_mut().zip(b.1) {
                                *x += y;
                            }
                            a
                        },
                    );
                // Assemble and solve the reduced camera system.
                let dim = nc * 6 + nl;
                let mut rhs = vec![0.0; dim];
                for (i, c) in cols.iter().enumerate() {
                    for a in 0..6 {
                        rhs[i * 6 + a] = c.rhs[a];
                    }
                }
                for k in 0..ng {
                    for a in 0..NL {
                        rhs[nc * 6 + k * NL + a] = gl[k][a] - rl[k][a];
                    }
                }
                let ll = |r: usize, c: usize| -> f64 {
                    let (kr, kc) = (r / NL, c / NL);
                    let d = if kr == kc { sll[kr][(r % NL, c % NL)] } else { 0.0 };
                    d - cl[kr * ng + kc][(r % NL, c % NL)]
                };
                let delta: Option<Vec<f64>> = if dim <= 6000 {
                    let mut s = faer::Mat::<f64>::zeros(dim, dim);
                    for (i, c) in cols.iter().enumerate() {
                        for a in 0..6 {
                            for b in 0..6 {
                                s[(i * 6 + b, i * 6 + a)] = c.diag[(b, a)];
                                for (j, m) in &c.off {
                                    s[(j * 6 + b, i * 6 + a)] = m[(b, a)];
                                }
                            }
                            for (k, m) in &c.lens {
                                for b in 0..NL {
                                    s[(nc * 6 + k * NL + b, i * 6 + a)] = m[(b, a)];
                                }
                            }
                        }
                    }
                    for r in 0..nl {
                        for c in 0..=r {
                            s[(nc * 6 + r, nc * 6 + c)] = ll(r, c);
                        }
                    }
                    use faer::linalg::solvers::Solve;
                    s.llt(faer::Side::Lower).ok().map(|f| {
                        let b = faer::Mat::from_fn(dim, 1, |i, _| rhs[i]);
                        let x = f.solve(&b);
                        (0..dim).map(|i| x[(i, 0)]).collect()
                    })
                } else {
                    // Symmetric product with the stored lower blocks.
                    let apply = |x: &[f64]| -> Vec<f64> {
                        let mut y: Vec<f64> = cols
                            .par_iter()
                            .enumerate()
                            .with_min_len(64)
                            .fold(
                                || vec![0.0; dim],
                                |mut y, (i, c)| {
                                    let xi = V6::from_column_slice(&x[i * 6..i * 6 + 6]);
                                    let mut yi = c.diag * xi;
                                    for (j, m) in &c.off {
                                        let r = m * xi;
                                        for a in 0..6 {
                                            y[j * 6 + a] += r[a];
                                        }
                                        yi += m.tr_mul(&V6::from_column_slice(&x[j * 6..j * 6 + 6]));
                                    }
                                    for (k, m) in &c.lens {
                                        let o = nc * 6 + k * NL;
                                        let r = m * xi;
                                        for a in 0..NL {
                                            y[o + a] += r[a];
                                        }
                                        yi += m.tr_mul(&VL::from_column_slice(&x[o..o + NL]));
                                    }
                                    for a in 0..6 {
                                        y[i * 6 + a] += yi[a];
                                    }
                                    y
                                },
                            )
                            .reduce(|| vec![0.0; dim], |mut a, b| {
                                a.iter_mut().zip(b).for_each(|(p, q)| *p += q);
                                a
                            });
                        for r in 0..nl {
                            for c in 0..nl {
                                y[nc * 6 + r] += ll(r, c) * x[nc * 6 + c];
                            }
                        }
                        y
                    };
                    let pre: Vec<M6> = cols.par_iter().map(|c| c.diag.try_inverse().unwrap_or_else(M6::identity)).collect();
                    let pl: Vec<MLL> = (0..ng)
                        .map(|k| (sll[k] - cl[k * ng + k]).try_inverse().unwrap_or_else(MLL::identity))
                        .collect();
                    let precond = |r: &[f64]| -> Vec<f64> {
                        let mut z = vec![0.0; dim];
                        for i in 0..nc {
                            let v = pre[i] * V6::from_column_slice(&r[i * 6..i * 6 + 6]);
                            z[i * 6..i * 6 + 6].copy_from_slice(v.as_slice());
                        }
                        for k in 0..ng {
                            let o = nc * 6 + k * NL;
                            let v = pl[k] * VL::from_column_slice(&r[o..o + NL]);
                            z[o..o + NL].copy_from_slice(v.as_slice());
                        }
                        z
                    };
                    Some(pcg(apply, precond, &rhs, 400, 1e-6))
                };
                let step = delta.filter(|d| d.iter().all(|v| v.is_finite()));
                let mut ok = false;
                if let Some(d) = step {
                    let (old_p, old_l, old_x) = (self.poses.to_vec(), self.lenses.to_vec(), self.pts.to_vec());
                    let dx: Vec<V3> = (0..np)
                        .into_par_iter()
                        .with_min_len(1024)
                        .map(|p| {
                            let mut g = -pts[p].g;
                            for i in start[p]..start[p + 1] {
                                let Some(q) = &lin[i] else { continue };
                                let c = self.obs[i].cam as usize * 6;
                                g -= q.jp.tr_mul(&(q.jc * V6::from_column_slice(&d[c..c + 6])));
                            }
                            for (k, h) in &pts[p].l {
                                let o = nc * 6 + k * NL;
                                g -= h.tr_mul(&VL::from_column_slice(&d[o..o + NL]));
                            }
                            vinv[p] * g
                        })
                        .collect();
                    for (i, p) in self.poses.iter_mut().enumerate() {
                        let v = &d[i * 6..i * 6 + 6];
                        p.r = orthonormal(&(exp(&V3::new(v[0], v[1], v[2])) * p.r));
                        p.c += V3::new(v[3], v[4], v[5]);
                    }
                    for (k, l) in self.lenses.iter_mut().enumerate() {
                        for a in 0..NL {
                            if self.free[a] {
                                l.p[a] += d[nc * 6 + k * NL + a];
                            }
                        }
                    }
                    for (x, d) in self.pts.iter_mut().zip(dx) {
                        *x += d;
                    }
                    let c1 = self.cost();
                    if c1.is_finite() && c1 < cost {
                        ok = true;
                        let gain = (cost - c1) / cost.max(1e-30);
                        cost = c1;
                        lambda = (lambda * 0.2f64).max(1e-9);
                        done += 1;
                        fails = 0;
                        if gain < 1e-4 {
                            done = iters;
                        }
                    } else {
                        self.poses.copy_from_slice(&old_p);
                        self.lenses.copy_from_slice(&old_l);
                        self.pts.copy_from_slice(&old_x);
                    }
                }
                if ok {
                    break;
                }
                lambda *= 8.0;
                fails += 1;
                if fails >= 8 {
                    break;
                }
            }
        }
        cost / self.obs.len().max(1) as f64
    }
}

/// Robust cost and weight for position priors: consumer GPS has outliers.
fn cauchy(e: f64) -> (f64, f64) {
    const C: f64 = 3.0;
    let q = e * e / (C * C);
    (C * C * q.ln_1p(), 1.0 / (1.0 + q))
}

pub fn pcg(apply: impl Fn(&[f64]) -> Vec<f64>, pre: impl Fn(&[f64]) -> Vec<f64>, b: &[f64], iters: usize, tol: f64) -> Vec<f64> {
    let dotp = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();
    let mut x = vec![0.0; b.len()];
    let mut r = b.to_vec();
    let mut z = pre(&r);
    let mut p = z.clone();
    let mut rz = dotp(&r, &z);
    let stop = rz.abs() * tol * tol;
    for _ in 0..iters {
        if rz.abs() <= stop || rz == 0.0 {
            break;
        }
        let ap = apply(&p);
        let den = dotp(&p, &ap);
        if den <= 0.0 || !den.is_finite() {
            break;
        }
        let a = rz / den;
        for i in 0..x.len() {
            x[i] += a * p[i];
            r[i] -= a * ap[i];
        }
        z = pre(&r);
        let n = dotp(&r, &z);
        let beta = n / rz;
        rz = n;
        for i in 0..p.len() {
            p[i] = z[i] + beta * p[i];
        }
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_poses_points_and_lens() {
        let truth = Lens { width: 4000, height: 3000, p: [0.78, 0.004, -0.003, -0.05, 0.02, 0.0, 0.0, 0.0] };
        let mut g = Rng(5);
        let mut u = || (g.next() >> 12) as f64 / (1u64 << 52) as f64 - 0.5;
        let mut poses = vec![];
        for i in 0..5 {
            for j in 0..6 {
                // Nadir: camera x = east, y = south, z = down; slightly tilted.
                let base = M3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, -1.0);
                let yaw = if i % 2 == 0 { 0.0 } else { 3.1 };
                poses.push(Pose { r: exp(&V3::new(u() * 0.1, u() * 0.1, yaw)) * base, c: V3::new(i as f64 * 25.0, j as f64 * 15.0, 100.0 + u() * 4.0) });
            }
        }
        let pts: Vec<V3> = (0..1500).map(|_| V3::new(50.0 + u() * 200.0, 40.0 + u() * 170.0, u() * 15.0)).collect();
        let mut obs = vec![];
        for (p, x) in pts.iter().enumerate() {
            let seen: Vec<Obs> = poses
                .iter()
                .enumerate()
                .filter_map(|(c, q)| {
                    let n = q.project(&truth, x)?;
                    (n.x.abs() < 0.5 && n.y.abs() < 0.375).then(|| Obs { cam: c as u32, pt: p as u32, uv: n + V2::new(u(), u()) * 2e-4, w: 1.0 })
                })
                .collect();
            if seen.len() >= 2 {
                obs.extend(seen);
            }
        }
        let mut ps: Vec<Pose> = poses.iter().map(|p| Pose { r: exp(&(V3::new(u(), u(), u()) * 0.05)) * p.r, c: p.c + V3::new(u(), u(), u()) * 4.0 }).collect();
        let mut xs: Vec<V3> = pts.iter().map(|p| p + V3::new(u(), u(), u()) * 5.0).collect();
        let start = Lens { p: [0.8, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], ..truth };
        let mut lens = [start];
        let prior: Vec<_> = poses.iter().map(|p| Some((p.c, V3::repeat(0.5)))).collect();
        let c = Problem {
            poses: &mut ps,
            lenses: &mut lens,
            group: &vec![0; poses.len()],
            pts: &mut xs,
            obs: &obs,
            cam_prior: &prior,
            pt_prior: &[],
            lens_prior: &[(start.p, [0.05, 0.02, 0.02, 0.2, 0.2, 0.01, 0.01, 0.2])],
            free: [true, true, true, true, true, false, false, false],
            sigma: 1e-4,
            huber: 3.0,
        }
        .solve(30);
        assert!(c < 2.0, "cost {c}");
        assert!((lens[0].p[0] - 0.78).abs() < 2e-3, "{:?}", lens[0].p);
        assert!((lens[0].p[3] + 0.05).abs() < 5e-3, "{:?}", lens[0].p);
        let worst = ps.iter().zip(&poses).map(|(a, b)| (a.c - b.c).norm()).fold(0.0, f64::max);
        assert!(worst < 0.6, "{worst}");
    }
}
