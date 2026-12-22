//! Dense stereo.
//!
//! Each pair of neighbouring photos is resampled so that matching pixels share
//! a row, then matched with semi-global matching on census codes. Work goes
//! coarse to fine: every pixel searches a short window around the disparity
//! found at half the resolution, so cost does not grow with terrain relief.
use crate::{geometry::*, pipeline::Scene};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

/// Chooses which photos to match with each other.
pub fn choose_pairs(sc: &Scene, per_photo: usize) -> Vec<(usize, usize)> {
    let mut shared: FxHashMap<(u32, u32), Vec<f32>> = Default::default();
    for p in &sc.recon.points {
        let rays: Vec<(u32, V3)> =
            p.obs.iter().filter_map(|o| Some((o.0, (sc.recon.poses[o.0 as usize]?.c - p.x).normalize()))).collect();
        for i in 0..rays.len() {
            for j in i + 1..rays.len() {
                shared.entry((rays[i].0, rays[j].0)).or_default().push(rays[i].1.dot(&rays[j].1).clamp(-1.0, 1.0).acos() as f32);
            }
        }
    }
    let mut by: Vec<Vec<(f32, usize)>> = vec![vec![]; sc.photos.len()];
    for ((a, b), mut ang) in shared {
        if ang.len() < 20 {
            continue;
        }
        let m = ang.len() / 2;
        let med = ang.select_nth_unstable_by(m, f32::total_cmp).1.to_degrees();
        // Narrow angles give poor heights; wide ones look too different.
        let f = if med < 12.0 { (med / 12.0).powi(2) } else if med > 28.0 { (28.0 / med).powi(3) } else { 1.0 };
        let s = (ang.len() as f32).min(600.0) * f;
        if med > 2.5 && med < 60.0 {
            by[a as usize].push((s, b as usize));
            by[b as usize].push((s, a as usize));
        }
    }
    let mut out = vec![];
    for (i, v) in by.iter_mut().enumerate() {
        v.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        // Prefer partners in different directions so that hidden sides are seen.
        let ci = sc.recon.poses[i].map(|p| p.c);
        let mut dirs: Vec<V3> = vec![];
        for (_, j) in v.iter() {
            if dirs.len() >= per_photo {
                break;
            }
            let d = (sc.recon.poses[*j].unwrap().c - ci.unwrap()).normalize();
            if dirs.iter().any(|e| e.dot(&d) > 0.9) {
                continue;
            }
            dirs.push(d);
            out.push((i.min(*j), i.max(*j)));
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Pixels of a rectified pair and how to get back to the world.
struct Rect {
    f: f64,
    base: f64,
    /// World to rectified axes.
    r: M3,
    c: V3,
    h: usize,
    oxa: f64,
    oxb: f64,
    oy: f64,
    dmin: f64,
    dmax: f64,
}

struct View8 {
    w: usize,
    h: usize,
    px: Vec<u8>,
    ok: Vec<bool>,
}

fn rectify(sc: &Scene, a: usize, b: usize) -> Option<(Rect, View8, View8)> {
    let (pa, pb) = (sc.recon.poses[a]?, sc.recon.poses[b]?);
    let base = (pb.c - pa.c).norm();
    let x = (pb.c - pa.c) / base;
    let look = pa.r.transpose() * V3::z() + pb.r.transpose() * V3::z();
    let z = look - x * look.dot(&x);
    if z.norm() < 0.6 {
        return None; // moving along the view axis
    }
    let z = z.normalize();
    let y = z.cross(&x);
    let r = M3::from_rows(&[x.transpose(), y.transpose(), z.transpose()]);
    let small = |i: usize| sc.photos[i].small.w.max(sc.photos[i].small.h) as f64;
    let f = (sc.lens(a).p[0] * small(a)).min(sc.lens(b).p[0] * small(b));

    // Depth range from the tie points of either photo.
    let mut zs: Vec<f64> = vec![];
    for p in &sc.recon.points {
        if p.obs.iter().any(|o| o.0 as usize == a || o.0 as usize == b) {
            let q = z.dot(&(p.x - pa.c));
            if q > 0.0 {
                zs.push(q);
            }
        }
    }
    if zs.len() < 15 {
        return None;
    }
    zs.sort_by(f64::total_cmp);
    let (lo, hi) = (zs[zs.len() / 100], zs[zs.len() - 1 - zs.len() / 100]);
    let pad = 0.25 * (hi - lo) + 0.03 * lo;
    let (zn, zf) = ((lo - pad).max(lo * 0.4), hi + pad);
    let (dmin, dmax) = (f * base / zf, f * base / zn);

    let extent = |i: usize| -> Option<[f64; 4]> {
        let (l, p) = (sc.lens(i), sc.recon.poses[i]?);
        let m = r * p.r.transpose();
        let mut e = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for k in 0..=8 {
            let t = k as f64 / 8.0;
            let (w, h) = (l.width as f64, l.height as f64);
            for (u, v) in [(t * w, 0.0), (t * w, h), (0.0, t * h), (w, t * h)] {
                let n = l.undistort(l.to_norm(u, v));
                let q = m * V3::new(n.x, n.y, 1.0);
                if q.z < 0.2 {
                    return None;
                }
                let (qx, qy) = (f * q.x / q.z, f * q.y / q.z);
                e = [e[0].min(qx), e[1].min(qy), e[2].max(qx), e[3].max(qy)];
            }
        }
        Some(e)
    };
    let (ea, eb) = (extent(a)?, extent(b)?);
    let (y0, y1) = (ea[1].max(eb[1]), ea[3].min(eb[3]));
    let (xa0, xa1) = (ea[0].max(eb[0] + dmin), ea[2].min(eb[2] + dmax));
    let (xb0, xb1) = (eb[0].max(ea[0] - dmax), eb[2].min(ea[2] - dmin));
    if y1 - y0 < 64.0 || xa1 - xa0 < 64.0 || xb1 - xb0 < 64.0 {
        return None;
    }
    let snap = |lo: f64, hi: f64| ((lo / 4.0).floor() * 4.0, (((hi - lo) / 4.0).ceil() * 4.0) as usize);
    let ((oxa, wa), (oxb, wb), (oy, h)) = (snap(xa0, xa1), snap(xb0, xb1), snap(y0, y1));
    if wa.max(wb).max(h) > 8 * small(a) as usize {
        return None;
    }
    let rc = Rect { f, base, r, c: pa.c, h, oxa, oxb, oy, dmin, dmax };
    let va = warp(sc, a, &rc, oxa, wa);
    let vb = warp(sc, b, &rc, oxb, wb);
    Some((rc, va, vb))
}

fn warp(sc: &Scene, i: usize, rc: &Rect, ox: f64, w: usize) -> View8 {
    const S: usize = 8;
    let l = sc.lens(i);
    let img = &sc.photos[i].small;
    let m = sc.recon.poses[i].unwrap().r * rc.r.transpose();
    let r2max = l.valid_r2();
    let (sx, sy) = (img.w as f64 / l.width as f64, img.h as f64 / l.height as f64);
    let (gw, gh) = (w / S + 2, rc.h / S + 2);
    let lattice: Vec<(f32, f32)> = (0..gw * gh)
        .map(|k| {
            let (x, y) = (((k % gw) * S) as f64 + 0.5 + ox, ((k / gw) * S) as f64 + 0.5 + rc.oy);
            let q = m * V3::new(x / rc.f, y / rc.f, 1.0);
            let (a, b) = (q.x / q.z, q.y / q.z);
            if q.z <= 0.0 || a * a + b * b > r2max * 1.3 {
                return (f32::NAN, f32::NAN);
            }
            let p = l.to_pixel(l.distort(a, b));
            ((p.x * sx - 0.5) as f32, (p.y * sy - 0.5) as f32)
        })
        .collect();
    let mut px = vec![0u8; w * rc.h];
    let mut ok = vec![false; w * rc.h];
    let gray = |o: usize| -> f32 { 0.299 * img.px[o] as f32 + 0.587 * img.px[o + 1] as f32 + 0.114 * img.px[o + 2] as f32 };
    for y in 0..rc.h {
        let (gy, ty) = (y / S, (y % S) as f32 / S as f32);
        for x in 0..w {
            let (gx, tx) = (x / S, (x % S) as f32 / S as f32);
            let k = gy * gw + gx;
            let (p, q, r, s) = (lattice[k], lattice[k + 1], lattice[k + gw], lattice[k + gw + 1]);
            let u = (p.0 * (1.0 - tx) + q.0 * tx) * (1.0 - ty) + (r.0 * (1.0 - tx) + s.0 * tx) * ty;
            let v = (p.1 * (1.0 - tx) + q.1 * tx) * (1.0 - ty) + (r.1 * (1.0 - tx) + s.1 * tx) * ty;
            if !(u >= 1.0 && v >= 1.0 && u < img.w as f32 - 2.0 && v < img.h as f32 - 2.0) {
                continue;
            }
            let (iu, iv) = (u as usize, v as usize);
            let (fu, fv) = (u - iu as f32, v - iv as f32);
            let o = (iv * img.w + iu) * 3;
            let n = o + img.w * 3;
            let g = (gray(o) * (1.0 - fu) + gray(o + 3) * fu) * (1.0 - fv) + (gray(n) * (1.0 - fu) + gray(n + 3) * fu) * fv;
            px[y * w + x] = (g + 0.5) as u8;
            ok[y * w + x] = true;
        }
    }
    View8 { w, h: rc.h, px, ok }
}

fn half(v: &View8) -> View8 {
    let (w, h) = (v.w / 2, v.h / 2);
    let mut px = vec![0; w * h];
    let mut ok = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            let i = 2 * y * v.w + 2 * x;
            let j = [i, i + 1, i + v.w, i + v.w + 1];
            px[y * w + x] = ((j.iter().map(|&k| v.px[k] as u32).sum::<u32>() + 2) / 4) as u8;
            ok[y * w + x] = j.iter().all(|&k| v.ok[k]);
        }
    }
    View8 { w, h, px, ok }
}

/// 9x7 census: which neighbours are darker than the centre.
fn census(v: &View8) -> Vec<u64> {
    let (w, h) = (v.w, v.h);
    let mut out = vec![0u64; w * h];
    if w < 9 || h < 7 {
        return out;
    }
    for y in 3..h - 3 {
        let row = &mut out[y * w..(y + 1) * w];
        let c = &v.px[y * w..(y + 1) * w];
        for dy in 0..7 {
            let r = &v.px[(y + dy - 3) * w..(y + dy - 2) * w];
            for dx in 0..9 {
                if dy == 3 && dx == 4 {
                    continue;
                }
                let n = &r[dx..];
                for x in 0..w - 8 {
                    row[x + 4] = row[x + 4] << 1 | (n[x] < c[x + 4]) as u64;
                }
            }
        }
    }
    out
}

const BAD: u8 = 60;
const P1: u8 = 7;
const PAD: usize = 16;

/// One aggregation step along a path. `prev` holds the neighbour's costs with
/// `PAD` high values on each side; `shift` aligns the two search windows.
#[inline(always)]
fn step<const D: usize>(cost: &[u8; D], prev: &[u8], pmin: u8, shift: i32, p2: u8, cur: &mut [u8], sum: &mut [u16; D]) -> u8 {
    let out: &mut [u8; D] = (&mut cur[PAD..PAD + D]).try_into().unwrap();
    if shift.unsigned_abs() as usize >= PAD - 1 {
        out.copy_from_slice(cost);
    } else {
        let o = (PAD as i32 + shift) as usize;
        let a: &[u8; D] = prev[o..o + D].try_into().unwrap();
        let b: &[u8; D] = prev[o - 1..o - 1 + D].try_into().unwrap();
        let c: &[u8; D] = prev[o + 1..o + 1 + D].try_into().unwrap();
        let cap = pmin.saturating_add(p2);
        for k in 0..D {
            let n = b[k].min(c[k]).saturating_add(P1);
            out[k] = a[k].min(n).min(cap) - pmin + cost[k];
        }
    }
    let mut m = 255u8;
    for k in 0..D {
        sum[k] += out[k] as u16;
        m = m.min(out[k]);
    }
    m
}

/// Matches `a` against `b`. `d0` is the first disparity tried at each pixel.
/// Returns disparities with NaN where the match is not trustworthy.
fn sgm<const D: usize>(a: &View8, b: &View8, d0: &[i16]) -> Vec<f32> {
    let (w, h) = (a.w, a.h);
    let (ca, cb) = (census(a), census(b));
    let n = w * h;
    let mut cost: Vec<[u8; D]> = vec![[0; D]; n];
    // `b` is stored right to left so that larger disparities are to the right.
    let m = 2 * D + 64;
    let mut rb = vec![0u64; b.w + 2 * m];
    let mut rv = vec![BAD; b.w + 2 * m];
    for y in 0..h {
        rv.fill(BAD);
        for x in 0..b.w {
            let i = m + b.w - 1 - x;
            rb[i] = cb[y * b.w + x];
            let edge = x < 4 || x + 4 >= b.w || y < 3 || y + 3 >= h;
            rv[i] = if b.ok[y * b.w + x] && !edge { 0 } else { BAD };
        }
        for x in 0..w {
            let p = y * w + x;
            if !a.ok[p] || x < 4 || x + 4 >= w || y < 3 || y + 3 >= h {
                continue;
            }
            let s = (m + b.w - 1) as i64 - x as i64 + d0[p] as i64;
            let c = &mut cost[p];
            if s < 0 || s as usize + D > rb.len() {
                c.fill(BAD);
                continue;
            }
            let s = s as usize;
            let v = ca[p];
            let (rb, rv): (&[u64; D], &[u8; D]) = (rb[s..s + D].try_into().unwrap(), rv[s..s + D].try_into().unwrap());
            for k in 0..D {
                c[k] = ((v ^ rb[k]).count_ones() as u8 + rv[k]).min(BAD);
            }
        }
    }
    drop((ca, cb));
    // Smoothness is cheaper to break where brightness changes.
    let p2 = |p: usize, q: usize| -> u8 { 100 - (a.px[p].abs_diff(a.px[q])).min(35) * 2 };
    let mut sum: Vec<[u16; D]> = vec![[0; D]; n];
    let stride = D + 2 * PAD;
    for dir in 0..2 {
        let mut prev = vec![255u8; 3 * w * stride];
        let mut cur = prev.clone();
        let (mut pm, mut cm) = (vec![0u8; 3 * w], vec![0u8; 3 * w]);
        let mut side = [vec![255u8; stride], vec![255u8; stride]];
        for yy in 0..h {
            let y = if dir == 0 { yy } else { h - 1 - yy };
            let mut smin = 0u8;
            for xx in 0..w {
                let x = if dir == 0 { xx } else { w - 1 - xx };
                let p = y * w + x;
                let c = &cost[p];
                let s = &mut sum[p];
                let bx = if dir == 0 { x.wrapping_sub(1) } else { x + 1 };
                let first = xx == 0;
                {
                    let (l, r) = side.split_at_mut(1);
                    let (src, dst) = if xx % 2 == 0 { (&l[0], &mut r[0]) } else { (&r[0], &mut l[0]) };
                    let (sh, q2) = if first { (99, 0) } else { ((d0[p] - d0[y * w + bx]) as i32, p2(p, y * w + bx)) };
                    smin = step(c, src, smin, sh, q2, dst, s);
                }
                // The three neighbours in the row already visited.
                let py = if dir == 0 { y.wrapping_sub(1) } else { y + 1 };
                for (k, dx) in [-1i32, 0, 1].into_iter().enumerate() {
                    let qx = x as i32 + dx;
                    let slot = (k * w + x) * stride;
                    let (sh, q2, from) = if yy == 0 || qx < 0 || qx >= w as i32 {
                        (99, 0, k * w + x)
                    } else {
                        let q = py * w + qx as usize;
                        ((d0[p] - d0[q]) as i32, p2(p, q), k * w + qx as usize)
                    };
                    cm[k * w + x] = step(c, &prev[from * stride..(from + 1) * stride], pm[from], sh, q2, &mut cur[slot..slot + stride], s);
                }
            }
            std::mem::swap(&mut prev, &mut cur);
            std::mem::swap(&mut pm, &mut cm);
        }
    }
    drop(cost);
    let mut out = vec![f32::NAN; n];
    let mut rbest = vec![(u16::MAX, 0u32); b.w];
    let mut lbest = vec![(0u16, 0i32, 0f32); w];
    for y in 0..h {
        rbest.fill((u16::MAX, 0));
        for x in 0..w {
            let p = y * w + x;
            lbest[x].1 = i32::MIN;
            if !a.ok[p] {
                continue;
            }
            let s = &sum[p];
            let mut mn = u16::MAX;
            for k in 0..D {
                mn = mn.min(s[k]);
            }
            let k = s.iter().position(|v| *v == mn).unwrap();
            let base = x as i32 - d0[p] as i32;
            for (j, &v) in s.iter().enumerate() {
                let xr = base - j as i32;
                if xr >= 0 && (xr as usize) < b.w && v < rbest[xr as usize].0 {
                    rbest[xr as usize] = (v, x as u32);
                }
            }
            if k == 0 || k + 1 == D {
                continue;
            }
            let second = s.iter().enumerate().filter(|(j, _)| j.abs_diff(k) > 1).map(|v| *v.1).min().unwrap_or(u16::MAX);
            if (second as u32) * 97 < mn as u32 * 100 {
                continue;
            }
            let (l, c, r) = (s[k - 1] as f32, mn as f32, s[k + 1] as f32);
            let den = l.max(r) - c;
            // Census costs have a V-shaped minimum.
            let sub = if den > 0.0 { 0.5 * (l - r) / den } else { 0.0 };
            lbest[x] = (mn, d0[p] as i32 + k as i32, sub);
        }
        for x in 0..w {
            let (_, d, sub) = lbest[x];
            if d == i32::MIN {
                continue;
            }
            let xr = x as i32 - d;
            if xr < 0 || xr as usize >= b.w || !b.ok[y * b.w + xr as usize] {
                continue;
            }
            if (rbest[xr as usize].1 as i32 - x as i32).abs() <= 1 {
                out[y * w + x] = d as f32 + sub;
            }
        }
    }
    out
}

/// Fills NaNs from progressively coarser averages.
pub fn push_pull(d: &mut [f32], w: usize, h: usize) {
    if w.min(h) < 2 || !d.iter().any(|v| v.is_nan()) {
        let (s, n) = d.iter().filter(|v| !v.is_nan()).fold((0.0, 0), |a, v| (a.0 + v, a.1 + 1));
        if n > 0 {
            d.iter_mut().filter(|v| v.is_nan()).for_each(|v| *v = s / n as f32);
        }
        return;
    }
    let (nw, nh) = (w.div_ceil(2), h.div_ceil(2));
    let mut c = vec![f32::NAN; nw * nh];
    for y in 0..nh {
        for x in 0..nw {
            let (mut s, mut n) = (0.0, 0);
            for (i, j) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (u, v) = (2 * x + i, 2 * y + j);
                if u < w && v < h && !d[v * w + u].is_nan() {
                    s += d[v * w + u];
                    n += 1;
                }
            }
            if n > 0 {
                c[y * nw + x] = s / n as f32;
            }
        }
    }
    push_pull(&mut c, nw, nh);
    for y in 0..h {
        for x in 0..w {
            if d[y * w + x].is_nan() {
                let (u, v) = ((x as f32 - 0.5) / 2.0, (y as f32 - 0.5) / 2.0);
                let (x0, y0) = (u.max(0.0) as usize, v.max(0.0) as usize);
                let (x1, y1) = ((x0 + 1).min(nw - 1), (y0 + 1).min(nh - 1));
                let (fx, fy) = ((u - x0 as f32).clamp(0.0, 1.0), (v - y0 as f32).clamp(0.0, 1.0));
                d[y * w + x] = (c[y0 * nw + x0] * (1.0 - fx) + c[y0 * nw + x1] * fx) * (1.0 - fy)
                    + (c[y1 * nw + x0] * (1.0 - fx) + c[y1 * nw + x1] * fx) * fy;
            }
        }
    }
}

/// Clears connected patches of similar values smaller than `min` pixels.
fn despeckle(d: &mut [f32], w: usize, h: usize, step: f32, min: usize) {
    let mut seen = vec![false; d.len()];
    let (mut stack, mut patch) = (vec![], vec![]);
    for i in 0..d.len() {
        if seen[i] || d[i].is_nan() {
            continue;
        }
        patch.clear();
        stack.push(i);
        seen[i] = true;
        while let Some(p) = stack.pop() {
            patch.push(p);
            let (x, y) = (p % w, p / w);
            let mut go = |q: usize| {
                if !seen[q] && (d[q] - d[p]).abs() <= step {
                    seen[q] = true;
                    stack.push(q);
                }
            };
            if x > 0 {
                go(p - 1);
            }
            if x + 1 < w {
                go(p + 1);
            }
            if y > 0 {
                go(p - w);
            }
            if y + 1 < h {
                go(p + w);
            }
        }
        if patch.len() < min {
            patch.iter().for_each(|&p| d[p] = f32::NAN);
        }
    }
}

/// Matches one pair and passes every surface point found to `emit`, together
/// with its colour.
pub fn match_pair(sc: &Scene, a: usize, b: usize, mut emit: impl FnMut(V3, [u8; 3])) -> usize {
    let Some((rc, va, vb)) = rectify(sc, a, b) else { return 0 };
    let (h1a, h1b) = (half(&va), half(&vb));
    let (h2a, h2b) = (half(&h1a), half(&h1b));
    // Disparity between pixel columns, before the crop offsets.
    let shift = rc.oxa - rc.oxb;
    let (lo, hi) = ((rc.dmin - shift) / 4.0, (rc.dmax - shift) / 4.0);
    let range = (hi - lo).ceil() as usize + 4;
    let coarse = |d: usize| vec![((lo + hi) / 2.0 - d as f64 / 2.0).round() as i16; h2a.w * h2a.h];
    let mut d = if range <= 32 {
        sgm::<32>(&h2a, &h2b, &coarse(32))
    } else if range <= 64 {
        sgm::<64>(&h2a, &h2b, &coarse(64))
    } else {
        sgm::<128>(&h2a, &h2b, &coarse(128))
    };
    let found = d.iter().filter(|v| !v.is_nan()).count();
    if found * 50 < d.len() {
        return 0;
    }
    despeckle(&mut d, h2a.w, h2a.h, 1.5, 12);
    let refine = |mut d: Vec<f32>, w: usize, h: usize, a: &View8, b: &View8| -> Vec<f32> {
        push_pull(&mut d, w, h);
        let d0: Vec<i16> = (0..a.w * a.h)
            .map(|p| {
                let (x, y) = ((p % a.w / 2).min(w - 1), (p / a.w / 2).min(h - 1));
                (2.0 * d[y * w + x]).round() as i16 - 16
            })
            .collect();
        sgm::<32>(a, b, &d0)
    };
    let mut d = refine(d, h2a.w, h2a.h, &h1a, &h1b);
    despeckle(&mut d, h1a.w, h1a.h, 1.5, 20);
    let mut d = refine(d, h1a.w, h1a.h, &va, &vb);
    despeckle(&mut d, va.w, va.h, 1.2, 60);

    let l = sc.lens(a);
    let pa = sc.recon.poses[a].unwrap();
    let m = pa.r * rc.r.transpose();
    let rt = rc.r.transpose();
    let img = &sc.photos[a].small;
    let (sx, sy) = (img.w as f64 / l.width as f64, img.h as f64 / l.height as f64);
    let mut n = 0;
    for y in 0..va.h {
        for x in 0..va.w {
            let v = d[y * va.w + x];
            if v.is_nan() {
                continue;
            }
            let disp = v as f64 + shift;
            if disp < rc.dmin * 0.8 || disp > rc.dmax * 1.3 {
                continue;
            }
            let z = rc.f * rc.base / disp;
            let q = V3::new((x as f64 + 0.5 + rc.oxa) / rc.f, (y as f64 + 0.5 + rc.oy) / rc.f, 1.0);
            let k = m * q;
            let p = l.to_pixel(l.distort(k.x / k.z, k.y / k.z));
            let (u, w) = ((p.x * sx).clamp(0.0, img.w as f64 - 1.0) as usize, (p.y * sy).clamp(0.0, img.h as f64 - 1.0) as usize);
            let o = (w * img.w + u) * 3;
            emit(rc.c + rt * (q * z), [img.px[o], img.px[o + 1], img.px[o + 2]]);
            n += 1;
        }
    }
    n
}

pub fn par_pairs(pairs: &[(usize, usize)], f: impl Fn(usize, usize, usize) + Sync) {
    pairs.par_iter().enumerate().with_max_len(1).for_each(|(i, p)| f(i, p.0, p.1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_finds_a_raised_block() {
        let (w, h) = (400, 160);
        let mut g = Rng(9);
        let mut noise: Vec<f32> = (0..600 * h).map(|_| (g.next() >> 56) as f32).collect();
        for _ in 0..2 {
            for i in 1..noise.len() - 1 {
                noise[i] = 0.25 * noise[i - 1] + 0.5 * noise[i] + 0.25 * noise[i + 1];
            }
        }
        // True disparity by left-image column: 20 px, and 31 px on the block.
        let truth = |x: usize, y: usize| if (150..250).contains(&x) && (40..120).contains(&y) { 31 } else { 20 };
        let mut a = View8 { w, h, px: vec![0; w * h], ok: vec![true; w * h] };
        let mut b = View8 { w, h, px: vec![0; w * h], ok: vec![true; w * h] };
        for y in 0..h {
            for x in 0..w {
                b.px[y * w + x] = noise[y * 600 + x + 100] as u8;
            }
        }
        for y in 0..h {
            for x in 0..w {
                a.px[y * w + x] = noise[y * 600 + x + 100 - truth(x, y)] as u8;
            }
        }
        let d = sgm::<32>(&a, &b, &vec![10; w * h]);
        let (mut good, mut bad) = (0, 0);
        for y in 10..h - 10 {
            for x in 40..w - 10 {
                let v = d[y * w + x];
                if !v.is_nan() {
                    if (v - truth(x, y) as f32).abs() < 0.6 { good += 1 } else { bad += 1 }
                }
            }
        }
        assert!(good > 40000 && bad * 50 < good, "{good} good, {bad} bad");
    }
}
