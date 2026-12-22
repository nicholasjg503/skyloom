//! Scale-invariant keypoints with 128-byte gradient-histogram descriptors.
use crate::image::Gray;

#[derive(Clone, Copy, Debug)]
pub struct Keypoint {
    /// Position in full-resolution pixels.
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub angle: f32,
}

#[repr(C, align(32))]
#[derive(Clone, Copy)]
pub struct Desc(pub [u8; 128]);

/// Descriptors are scaled so that `dot(d, d)` is about this.
pub const DESC_NORM: f32 = 512.0 * 512.0;

#[derive(Default, Clone)]
pub struct Features {
    /// Coarsest scale first.
    pub kps: Vec<Keypoint>,
    pub desc: Vec<Desc>,
}

#[inline(always)]
pub fn dot(a: &Desc, b: &Desc) -> u32 {
    let mut s = 0i32;
    for i in 0..128 {
        s += a.0[i] as i32 * b.0[i] as i32;
    }
    s as u32
}

const SCALES: usize = 3;
const SIGMA0: f32 = 1.6;

struct Plane {
    w: usize,
    h: usize,
    px: Vec<f32>,
}

fn blur(src: &Plane, sigma: f32) -> Plane {
    let r = (sigma * 3.0).ceil().max(1.0) as usize;
    let mut k: Vec<f32> = (0..=r).map(|i| (-0.5 * (i as f32 / sigma).powi(2)).exp()).collect();
    let s = k[0] + 2.0 * k[1..].iter().sum::<f32>();
    k.iter_mut().for_each(|v| *v /= s);
    let (w, h) = (src.w, src.h);
    let mut tmp = vec![0f32; w * h];
    let mut pad = vec![0f32; w + 2 * r];
    for y in 0..h {
        let row = &src.px[y * w..(y + 1) * w];
        pad[..r].fill(row[0]);
        pad[r..r + w].copy_from_slice(row);
        pad[r + w..].fill(row[w - 1]);
        let out = &mut tmp[y * w..(y + 1) * w];
        for (o, &v) in out.iter_mut().zip(row) {
            *o = v * k[0];
        }
        for (i, &c) in k.iter().enumerate().skip(1) {
            let (a, b) = (&pad[r - i..r - i + w], &pad[r + i..r + i + w]);
            for x in 0..w {
                out[x] += c * (a[x] + b[x]);
            }
        }
    }
    let mut px = vec![0f32; w * h];
    for y in 0..h {
        let out = &mut px[y * w..(y + 1) * w];
        for (o, &v) in out.iter_mut().zip(&tmp[y * w..(y + 1) * w]) {
            *o = v * k[0];
        }
        for (i, &c) in k.iter().enumerate().skip(1) {
            let ya = y.saturating_sub(i);
            let yb = (y + i).min(h - 1);
            let (a, b) = (&tmp[ya * w..(ya + 1) * w], &tmp[yb * w..(yb + 1) * w]);
            for x in 0..w {
                out[x] += c * (a[x] + b[x]);
            }
        }
    }
    Plane { w, h, px }
}

/// atan2 to about 0.01 rad; plenty for 10-degree histogram bins.
#[inline(always)]
fn fast_atan2(y: f32, x: f32) -> f32 {
    let (ax, ay) = (x.abs(), y.abs());
    let a = ax.min(ay) / (ax.max(ay) + 1e-12);
    let s = a * a;
    let r = ((-0.046_496_475 * s + 0.159_314_22) * s - 0.327_622_76) * s * a + a;
    let r = if ay > ax { std::f32::consts::FRAC_PI_2 - r } else { r };
    let r = if x < 0.0 { std::f32::consts::PI - r } else { r };
    if y < 0.0 {
        -r
    } else {
        r
    }
}

struct Cand {
    x: f32,
    y: f32,
    lvl: usize,
    sigma: f32,
    resp: f32,
}

/// Detects up to about `max` keypoints. `to_full` converts this image's pixels
/// to full-resolution pixels.
pub fn extract(img: &Gray, max: usize, to_full: f32) -> Features {
    let base = Plane { w: img.w, h: img.h, px: img.px.clone() };
    let mut base = blur(&base, (SIGMA0 * SIGMA0 - 0.25).sqrt());
    let k = 2f32.powf(1.0 / SCALES as f32);
    let mut found: Vec<(Keypoint, Desc, f32)> = vec![];
    let mut oct = 1.0f32;
    let n_oct = ((img.w.min(img.h) as f32 / 24.0).log2().floor() as usize).clamp(1, 7);
    for o in 0..n_oct {
        let mut g = vec![base];
        for i in 1..SCALES + 3 {
            let prev = SIGMA0 * k.powi(i as i32 - 1);
            let s = blur(&g[i - 1], prev * (k * k - 1.0).sqrt());
            g.push(s);
        }
        let dog: Vec<Vec<f32>> = (0..SCALES + 2).map(|i| g[i + 1].px.iter().zip(&g[i].px).map(|(a, b)| a - b).collect()).collect();
        let mut c = extrema(&dog, g[0].w, g[0].h, k);
        // Octave o covers a quarter of the area of the one before it. Each gets
        // its share plus slack; the final selection balances them.
        let quota = (max as f32 * 1.3 * if o == 0 { 0.8 } else { 0.5 }) as usize;
        c = balance(c, g[0].w, g[0].h, quota.max(200));
        for p in &c {
            describe(&g[p.lvl], p, |angle, d| {
                found.push((
                    Keypoint { x: (p.x + 0.5) * oct * to_full, y: (p.y + 0.5) * oct * to_full, scale: p.sigma * oct * to_full, angle },
                    d,
                    p.resp,
                ))
            });
        }
        let s = &g[SCALES];
        let (w, h) = (s.w / 2, s.h / 2);
        if w < 24 || h < 24 {
            break;
        }
        let mut px = vec![0f32; w * h];
        // Averaging 2x2 keeps pixel centres aligned between octaves.
        for y in 0..h {
            for x in 0..w {
                let i = 2 * y * s.w + 2 * x;
                px[y * w + x] = 0.25 * (s.px[i] + s.px[i + 1] + s.px[i + s.w] + s.px[i + s.w + 1]);
            }
        }
        base = Plane { w, h, px };
        oct *= 2.0;
    }
    if found.len() > max {
        found.sort_by(|a, b| b.2.total_cmp(&a.2));
        found.truncate(max);
    }
    found.sort_by(|a, b| b.0.scale.total_cmp(&a.0.scale));
    Features { kps: found.iter().map(|f| f.0).collect(), desc: found.iter().map(|f| f.1).collect() }
}

fn extrema(dog: &[Vec<f32>], w: usize, h: usize, k: f32) -> Vec<Cand> {
    const PRE: f32 = 0.004;
    const CONTRAST: f32 = 0.0055;
    let mut out = vec![];
    let b = 8;
    if w <= 2 * b || h <= 2 * b {
        return out;
    }
    let mut mask = vec![false; w];
    for l in 1..=SCALES {
        let (d0, d1, d2) = (&dog[l - 1], &dog[l], &dog[l + 1]);
        for y in b..h - b {
            let i0 = y * w;
            let r = &d1[i0..i0 + w];
            let (up, dn) = (&d1[i0 - w..i0], &d1[i0 + w..i0 + 2 * w]);
            // Vectorised rejection on the four direct neighbours.
            for x in b..w - b {
                let v = r[x];
                let hi = v > r[x - 1] && v > r[x + 1] && v > up[x] && v > dn[x];
                let lo = v < r[x - 1] && v < r[x + 1] && v < up[x] && v < dn[x];
                mask[x] = (v.abs() > PRE) & (hi | lo);
            }
            for x in b..w - b {
                if !mask[x] {
                    continue;
                }
                let i = i0 + x;
                let v = d1[i];
                let s = v.signum();
                let av = v * s;
                let ok = [d0, d1, d2].iter().enumerate().all(|(li, d)| {
                    [i - w - 1, i - w, i - w + 1, i - 1, i, i + 1, i + w - 1, i + w, i + w + 1]
                        .iter()
                        .all(|&j| (li == 1 && j == i) || d[j] * s < av)
                });
                if !ok {
                    continue;
                }
                let (dx, dy, ds) = (0.5 * (d1[i + 1] - d1[i - 1]), 0.5 * (d1[i + w] - d1[i - w]), 0.5 * (d2[i] - d0[i]));
                let (xx, yy, ss) = (d1[i + 1] + d1[i - 1] - 2.0 * v, d1[i + w] + d1[i - w] - 2.0 * v, d2[i] + d0[i] - 2.0 * v);
                let xy = 0.25 * (d1[i + w + 1] - d1[i + w - 1] - d1[i - w + 1] + d1[i - w - 1]);
                let xs = 0.25 * (d2[i + 1] - d2[i - 1] - d0[i + 1] + d0[i - 1]);
                let ys = 0.25 * (d2[i + w] - d2[i - w] - d0[i + w] + d0[i - w]);
                let det = xx * yy - xy * xy;
                let tr = xx + yy;
                if det <= 0.0 || tr * tr * 10.0 > 121.0 * det {
                    continue;
                }
                let m = nalgebra::Matrix3::new(xx, xy, xs, xy, yy, ys, xs, ys, ss);
                let Some(inv) = m.try_inverse() else { continue };
                let off = -(inv * nalgebra::Vector3::new(dx, dy, ds));
                if off.amax() > 1.0 {
                    continue;
                }
                let resp = (v + 0.5 * (dx * off.x + dy * off.y + ds * off.z)).abs();
                if resp < CONTRAST {
                    continue;
                }
                let lvl = (l as f32 + off.z).round().clamp(1.0, SCALES as f32) as usize;
                out.push(Cand { x: x as f32 + off.x, y: y as f32 + off.y, lvl, sigma: SIGMA0 * k.powf(l as f32 + off.z), resp });
            }
        }
    }
    out
}

/// Keeps the strongest candidates while spreading them over the image.
fn balance(mut c: Vec<Cand>, w: usize, h: usize, max: usize) -> Vec<Cand> {
    if c.len() <= max {
        return c;
    }
    const N: usize = 16;
    c.sort_by(|a, b| b.resp.total_cmp(&a.resp));
    let cap = (max * 2 / (N * N)).max(2);
    let mut n = [0usize; N * N];
    let (mut keep, mut rest) = (vec![], vec![]);
    for p in c {
        let i = (p.y as usize * N / h).min(N - 1) * N + (p.x as usize * N / w).min(N - 1);
        if n[i] < cap {
            n[i] += 1;
            keep.push(p);
        } else {
            rest.push(p);
        }
    }
    keep.truncate(max);
    let short = max - keep.len();
    keep.extend(rest.into_iter().take(short));
    keep
}

fn describe(img: &Plane, p: &Cand, mut emit: impl FnMut(f32, Desc)) {
    use std::f32::consts::TAU;
    let (w, h) = (img.w as i32, img.h as i32);
    let (ix, iy) = (p.x.round() as i32, p.y.round() as i32);
    let grad = |x: i32, y: i32| {
        let i = (y * w + x) as usize;
        (img.px[i + 1] - img.px[i - 1], img.px[i + w as usize] - img.px[i - w as usize])
    };
    // Dominant orientation.
    let s = 1.5 * p.sigma;
    let r = (3.0 * s).round() as i32;
    let mut hist = [0f32; 36];
    let e = -0.5 / (s * s);
    for y in (iy - r).max(1)..=(iy + r).min(h - 2) {
        for x in (ix - r).max(1)..=(ix + r).min(w - 2) {
            let (gx, gy) = grad(x, y);
            let (dx, dy) = (x as f32 - p.x, y as f32 - p.y);
            let m = (gx * gx + gy * gy).sqrt() * (e * (dx * dx + dy * dy)).exp();
            let b = (fast_atan2(gy, gx) * (36.0 / TAU) + 36.5) as usize % 36;
            hist[b] += m;
        }
    }
    for _ in 0..2 {
        let c = hist;
        for i in 0..36 {
            hist[i] = 0.25 * c[(i + 35) % 36] + 0.5 * c[i] + 0.25 * c[(i + 1) % 36];
        }
    }
    let top = hist.iter().fold(0f32, |a, &b| a.max(b));
    if top <= 0.0 {
        return;
    }
    let mut peaks: Vec<(f32, f32)> = (0..36)
        .filter_map(|i| {
            let (a, b, c) = (hist[(i + 35) % 36], hist[i], hist[(i + 1) % 36]);
            (b > a && b >= c && b >= 0.85 * top).then(|| (b, (i as f32 + 0.5 * (a - c) / (a - 2.0 * b + c)) * TAU / 36.0))
        })
        .collect();
    peaks.sort_by(|a, b| b.0.total_cmp(&a.0));
    for &(_, angle) in peaks.iter().take(2) {
        let (sn, cs) = angle.sin_cos();
        let cell = 3.0 * p.sigma;
        let r = (cell * std::f32::consts::SQRT_2 * 2.5 + 0.5) as i32;
        let mut d = [0f32; 128];
        for y in (iy - r).max(1)..=(iy + r).min(h - 2) {
            for x in (ix - r).max(1)..=(ix + r).min(w - 2) {
                let (dx, dy) = (x as f32 - p.x, y as f32 - p.y);
                let u = (cs * dx + sn * dy) / cell;
                let v = (-sn * dx + cs * dy) / cell;
                let (bu, bv) = (u + 1.5, v + 1.5);
                if bu <= -1.0 || bv <= -1.0 || bu >= 4.0 || bv >= 4.0 {
                    continue;
                }
                let (gx, gy) = grad(x, y);
                let m = (gx * gx + gy * gy).sqrt() * (-(u * u + v * v) / 8.0).exp();
                let bo = (fast_atan2(gy, gx) - angle) * (8.0 / TAU) + 16.0;
                let (fu, fv, fo) = (bu.floor(), bv.floor(), bo.floor());
                let (tu, tv, to) = (bu - fu, bv - fv, bo - fo);
                let oi = fo as usize;
                for (j, wv) in [(0, 1.0 - tv), (1, tv)] {
                    let vj = fv as i32 + j;
                    if !(0..4).contains(&vj) {
                        continue;
                    }
                    for (i, wu) in [(0, 1.0 - tu), (1, tu)] {
                        let ui = fu as i32 + i;
                        if !(0..4).contains(&ui) {
                            continue;
                        }
                        let q = (vj * 4 + ui) as usize * 8;
                        let mw = m * wv * wu;
                        d[q + oi % 8] += mw * (1.0 - to);
                        d[q + (oi + 1) % 8] += mw * to;
                    }
                }
            }
        }
        // Clip strong gradients, then take the square root of the L1-normalised
        // histogram so that the dot product compares distributions.
        let n = d.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-9);
        d.iter_mut().for_each(|v| *v = (*v / n).min(0.2));
        let l1 = d.iter().sum::<f32>().max(1e-9);
        let mut q = Desc([0; 128]);
        for (o, v) in q.0.iter_mut().zip(&d) {
            *o = ((v / l1).sqrt() * 512.0 + 0.5).min(255.0) as u8;
        }
        emit(angle, q);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(w: usize, h: usize, f: impl Fn(f32, f32) -> (f32, f32)) -> Gray {
        // Smooth random blobs evaluated at transformed coordinates.
        let mut r = 12345u32;
        let mut rnd = || {
            r = r.wrapping_mul(1664525).wrapping_add(1013904223);
            (r >> 8) as f32 / (1 << 24) as f32
        };
        let blobs: Vec<[f32; 4]> = (0..500).map(|_| [rnd() * 600.0 - 100.0, rnd() * 600.0 - 100.0, 2.0 + rnd() * 6.0, rnd() - 0.5]).collect();
        let mut px = vec![0.5f32; w * h];
        for y in 0..h {
            for x in 0..w {
                let (u, v) = f(x as f32, y as f32);
                for b in &blobs {
                    let d = ((u - b[0]).powi(2) + (v - b[1]).powi(2)) / (b[2] * b[2]);
                    if d < 12.0 {
                        px[y * w + x] += b[3] * (-0.5 * d).exp();
                    }
                }
            }
        }
        Gray { w, h, px }
    }

    #[test]
    fn matches_survive_rotation_and_scale() {
        let a = extract(&scene(400, 400, |x, y| (x, y)), 1000, 1.0);
        let (s, c) = 0.6f32.sin_cos();
        let z = 1.3;
        let b = extract(&scene(400, 400, |x, y| (200.0 + z * (c * (x - 200.0) - s * (y - 200.0)), 200.0 + z * (s * (x - 200.0) + c * (y - 200.0)))), 1000, 1.0);
        let (mut good, mut all) = (0, 0);
        for (i, d) in b.desc.iter().enumerate() {
            let mut sims: Vec<(u32, usize)> = a.desc.iter().enumerate().map(|(j, e)| (dot(d, e), j)).collect();
            sims.sort_by(|p, q| q.0.cmp(&p.0));
            let dist = |s: u32| (2.0 - 2.0 * s as f32 / DESC_NORM).max(0.0);
            if dist(sims[0].0) < 0.6 * dist(sims[1].0) {
                all += 1;
                let (k, q) = (&b.kps[i], &a.kps[sims[0].1]);
                let (x, y) = (k.x - 200.5, k.y - 200.5);
                let (u, v) = (200.5 + z * (c * x - s * y), 200.5 + z * (s * x + c * y));
                good += ((u - q.x).hypot(v - q.y) < 2.0) as usize;
            }
        }
        assert!(all > 50 && good * 10 > all * 9, "{good}/{all}");
    }
}
