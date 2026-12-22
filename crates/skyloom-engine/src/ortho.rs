//! True orthophoto: every ground pixel is coloured from the photo that sees it
//! most squarely, with exposure evened out and seams blended in two bands.
use crate::{
    dem::Grid,
    geometry::*,
    image::{self, Rgb},
    pipeline::{Progress, Scene},
};
use anyhow::Result;
use rayon::prelude::*;
use skyloom_geo::{tiff::TILE, Compression, GeoTransform, SampleType, TiffWriter};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
};

/// Per-photo gain and per-lens falloff, in log space for each channel.
struct Colour {
    gain: Vec<[f32; 3]>,
    fall: Vec<[[f32; 2]; 3]>,
}

fn balance(sc: &Scene) -> Colour {
    let n = sc.photos.len();
    let ng = sc.recon.lenses.len();
    // Colour of each tie point in each photo, with squared image radius.
    let step = (sc.recon.points.len() / 60_000).max(1);
    let rows: Vec<Vec<(usize, f64, [f64; 3])>> = sc
        .recon
        .points
        .par_iter()
        .step_by(step)
        .map(|p| {
            p.obs
                .iter()
                .filter_map(|&(i, _)| {
                    let i = i as usize;
                    let l = sc.lens(i);
                    let q = sc.recon.poses[i]?.project(l, &p.x)?;
                    let im = &sc.photos[i].small;
                    let px = l.to_pixel(q);
                    let (u, v) = (px.x / l.width as f64 * im.w as f64, px.y / l.height as f64 * im.h as f64);
                    if u < 2.0 || v < 2.0 || u >= im.w as f64 - 3.0 || v >= im.h as f64 - 3.0 {
                        return None;
                    }
                    let mut c = [0f64; 3];
                    for y in v as usize - 1..=v as usize + 1 {
                        for x in u as usize - 1..=u as usize + 1 {
                            for k in 0..3 {
                                c[k] += im.px[(y * im.w + x) * 3 + k] as f64;
                            }
                        }
                    }
                    let ok = c.iter().all(|v| (9.0 * 8.0..9.0 * 248.0).contains(v));
                    ok.then(|| (i, q.norm_squared() * 4.0, c.map(|v| (v / 9.0).ln())))
                })
                .collect()
        })
        .filter(|r: &Vec<_>| r.len() >= 2)
        .collect();
    let dim = n + 2 * ng;
    let mut out = Colour { gain: vec![[0.0; 3]; n], fall: vec![[[0.0; 2]; 3]; ng] };
    for ch in 0..3 {
        let mut x = vec![0.0; dim];
        for round in 0..3 {
            let mut diag = vec![1e-3; dim];
            for (k, d) in diag.iter_mut().enumerate() {
                *d = if k < n { 2.0 } else { 20.0 };
            }
            let ridge = diag.clone();
            let mut b = vec![0.0; dim];
            let mut eqs: Vec<([(usize, f64); 6], f64)> = vec![];
            for r in &rows {
                for w in r.windows(2) {
                    let (p, q) = (&w[0], &w[1]);
                    let (gp, gq) = (n + 2 * sc.group[p.0], n + 2 * sc.group[q.0]);
                    let e = [(p.0, 1.0), (q.0, -1.0), (gp, p.1), (gp + 1, p.1 * p.1), (gq, -q.1), (gq + 1, -q.1 * q.1)];
                    let y = p.2[ch] - q.2[ch];
                    let res = y - e.iter().map(|(i, c)| c * x[*i]).sum::<f64>();
                    if res.abs() > if round == 0 { 0.6 } else { 0.25 } {
                        continue;
                    }
                    for (i, c) in e {
                        b[i] += c * y;
                        diag[i] += c * c;
                    }
                    eqs.push((e, y));
                }
            }
            x = crate::bundle::pcg(
                |v| {
                    let mut o: Vec<f64> = v.iter().zip(&ridge).map(|(a, r)| a * r).collect();
                    for (e, _) in &eqs {
                        let s: f64 = e.iter().map(|(i, c)| c * v[*i]).sum();
                        for (i, c) in e {
                            o[*i] += c * s;
                        }
                    }
                    o
                },
                |r| r.iter().zip(&diag).map(|(a, d)| a / d).collect(),
                &b,
                200,
                1e-6,
            );
        }
        let mean = x[..n].iter().sum::<f64>() / n as f64;
        for i in 0..n {
            out.gain[i][ch] = -(x[i] - mean).clamp(-1.0, 1.0) as f32;
        }
        for g in 0..ng {
            out.fall[g][ch] = [-x[n + 2 * g] as f32, -x[n + 2 * g + 1] as f32];
        }
    }
    out
}

struct Mips {
    /// Halving each time.
    lv: Vec<Rgb>,
}

fn halve(s: &Rgb) -> Rgb {
    let (w, h) = ((s.w / 2).max(1), (s.h / 2).max(1));
    let mut px = vec![0u8; w * h * 3];
    let right = if s.w > 1 { 3 } else { 0 };
    let down = if s.h > 1 { s.w * 3 } else { 0 };
    for y in 0..h {
        let r = &s.px[2 * y * s.w * 3..];
        for x in 0..w {
            for c in 0..3 {
                let i = 6 * x + c;
                px[(y * w + x) * 3 + c] = ((r[i] as u32 + r[i + right] as u32 + r[i + down] as u32 + r[i + right + down] as u32 + 2) / 4) as u8;
            }
        }
    }
    Rgb { w, h, px }
}

/// Decoded photos, bounded by memory; least recently used go first.
struct Cache<'a> {
    sc: &'a Scene,
    cap: usize,
    map: Mutex<(HashMap<usize, (Arc<OnceLock<Arc<Mips>>>, usize)>, usize)>,
    decodes: AtomicUsize,
}

impl Cache<'_> {
    fn get(&self, i: usize) -> Arc<Mips> {
        let cell = {
            let mut g = self.map.lock().unwrap();
            g.1 += 1;
            let now = g.1;
            let c = {
                let e = g.0.entry(i).or_insert_with(|| (Default::default(), now));
                e.1 = now;
                e.0.clone()
            };
            while g.0.len() > self.cap {
                let old = *g.0.iter().min_by_key(|e| e.1 .1).unwrap().0;
                g.0.remove(&old);
            }
            c
        };
        cell.get_or_init(|| {
            self.decodes.fetch_add(1, Ordering::Relaxed);
            // The file was decoded once already, so failure here means it vanished.
            let full = image::decode(&self.sc.photos[i].path).unwrap_or_else(|_| self.sc.photos[i].small.clone());
            let mut lv = vec![full];
            for k in 0..5 {
                let n = halve(&lv[k]);
                lv.push(n);
            }
            Arc::new(Mips { lv })
        })
        .clone()
    }
}

pub fn memory_total() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| s.lines().next()?.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(8 << 30, |k| k * 1024)
}

#[inline]
fn bilinear(im: &Rgb, u: f32, v: f32) -> [f32; 3] {
    let (u, v) = (u.clamp(0.0, im.w as f32 - 1.001), v.clamp(0.0, im.h as f32 - 1.001));
    let (x, y) = (u as usize, v as usize);
    let (fx, fy) = (u - x as f32, v - y as f32);
    let i = (y * im.w + x) * 3;
    let j = i + im.w * 3;
    let p = &im.px;
    std::array::from_fn(|c| {
        (p[i + c] as f32 * (1.0 - fx) + p[i + 3 + c] as f32 * fx) * (1.0 - fy) + (p[j + c] as f32 * (1.0 - fx) + p[j + 3 + c] as f32 * fx) * fy
    })
}

const NONE: u16 = u16::MAX;
const TOP: usize = 4;

/// Picks a photo for each cell of a coarse grid over the map.
struct Labels {
    w: usize,
    h: usize,
    cell: f64,
    best: Vec<u16>,
}

fn label(sc: &Scene, dsm: &Grid, cell: f64) -> Labels {
    let w = (dsm.w as f64 * dsm.cell / cell).ceil() as usize;
    let h = (dsm.h as f64 * dsm.cell / cell).ceil() as usize;
    let zs: Vec<f32> = dsm.z.iter().step_by(97).copied().filter(|z| !z.is_nan()).collect();
    let zmax = dsm.z.par_iter().copied().filter(|z| !z.is_nan()).reduce(|| f32::MIN, f32::max) as f64;
    let zmid = zs.iter().sum::<f32>() as f64 / zs.len().max(1) as f64;
    struct Cam {
        i: usize,
        p: Pose,
        l: Lens,
        r2: f64,
        reach: f64,
        foot: V2,
    }
    let cams: Vec<Cam> = (0..sc.photos.len())
        .filter_map(|i| {
            let p = sc.recon.poses[i]?;
            let l = *sc.lens(i);
            // Ground footprint as a circle, for a quick rejection.
            let hgt = (p.c.z - zmid).max(1.0);
            let hit = |u: f64, v: f64| -> Option<V2> {
                let n = l.undistort(l.to_norm(u, v));
                let d = p.r.transpose() * V3::new(n.x, n.y, 1.0);
                (d.z < -0.05 * d.norm()).then(|| V2::new(p.c.x - d.x / d.z * hgt, p.c.y - d.y / d.z * hgt))
            };
            let (lw, lh) = (l.width as f64, l.height as f64);
            let foot = hit(lw / 2.0, lh / 2.0)?;
            let reach = [(0.0, 0.0), (lw, 0.0), (0.0, lh), (lw, lh)]
                .iter()
                .map(|&(u, v)| hit(u, v).map_or(20.0 * hgt, |q| (q - foot).norm()))
                .fold(0.0, f64::max)
                * 1.4;
            Some(Cam { i, p, l, r2: l.valid_r2(), reach, foot })
        })
        .collect();
    let mut cand = vec![[(f32::MAX, NONE); TOP]; w * h];
    cand.par_chunks_mut(w * 32).enumerate().for_each(|(b, rows)| {
        for (k, out) in rows.iter_mut().enumerate() {
            let (cx, cy) = (k % w, b * 32 + k / w);
            let (x, y) = (dsm.x0 + (cx as f64 + 0.5) * cell, dsm.y0 - (cy as f64 + 0.5) * cell);
            let z = dsm.sample(x, y);
            if z.is_nan() {
                continue;
            }
            let g = V3::new(x, y, z as f64);
            let mut list: Vec<(f32, usize)> = vec![];
            for (ci, c) in cams.iter().enumerate() {
                if (c.foot - V2::new(x, y)).norm_squared() > c.reach * c.reach {
                    continue;
                }
                let q = c.p.cam(&g);
                if q.z <= 0.0 {
                    continue;
                }
                let (u, v) = (q.x / q.z, q.y / q.z);
                if u * u + v * v > c.r2 {
                    continue;
                }
                let n = c.l.distort(u, v);
                let (mx, my) = (0.5 * c.l.width as f64 / c.l.long(), 0.5 * c.l.height as f64 / c.l.long());
                let edge = (mx - n.x.abs()).min(my - n.y.abs());
                if edge < 0.012 {
                    continue;
                }
                let d = c.p.c - g;
                let tilt = d.xy().norm() / d.z.max(1.0);
                let far = d.norm() / (c.p.c.z - zmid).max(1.0);
                let border = (0.05 - edge).max(0.0) * 6.0;
                list.push((((tilt + border) * (0.5 + 0.5 * far)) as f32, ci));
            }
            list.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut n = 0;
            for &(s, ci) in list.iter().take(12) {
                let d = cams[ci].p.c - g;
                let hd = d.xy().norm();
                // Walk towards the camera until above everything.
                let mut hidden = false;
                if hd > 1e-3 && zmax > g.z {
                    let rise = d.z / hd;
                    let stop = ((zmax - g.z) / rise.max(0.05)).min(hd);
                    let (ux, uy) = (d.x / hd, d.y / hd);
                    let mut t = dsm.cell * 2.0;
                    while t < stop {
                        if let Some(i) = dsm.at(x + ux * t, y + uy * t) {
                            if dsm.z[i] as f64 > g.z + rise * t + 0.25 + 1.5 * dsm.cell {
                                hidden = true;
                                break;
                            }
                        }
                        t += dsm.cell * 1.5;
                    }
                }
                if !hidden {
                    out[n] = (s, cams[ci].i as u16);
                    n += 1;
                    if n == TOP {
                        break;
                    }
                }
            }
            if n == 0 && !list.is_empty() {
                out[0] = (list[0].0 + 10.0, cams[list[0].1].i as u16);
            }
        }
    });
    // Smooth the choice: a photo common nearby is cheaper.
    let mut best: Vec<u16> = cand.iter().map(|c| c[0].1).collect();
    for _ in 0..4 {
        let prev = best.clone();
        best.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            for x in 0..w {
                let c = &cand[y * w + x];
                if c[1].1 == NONE {
                    continue;
                }
                let mut top = (f32::MAX, c[0].1);
                for (s, i) in c.iter().filter(|c| c.1 != NONE) {
                    let mut same = 0;
                    for yy in y.saturating_sub(2)..(y + 3).min(h) {
                        for xx in x.saturating_sub(2)..(x + 3).min(w) {
                            same += (prev[yy * w + xx] == *i) as u32;
                        }
                    }
                    let e = s - 0.012 * same as f32;
                    if e < top.0 {
                        top = (e, *i);
                    }
                }
                row[x] = top.1;
            }
        });
    }
    Labels { w, h, cell, best }
}

/// Soft membership of photo `id` over a window of label cells.
fn feather(lb: &Labels, id: u16, x0: i64, y0: i64, w: usize, h: usize, r: usize) -> Vec<f32> {
    let (pw, ph) = (w + 4 * r, h + 4 * r);
    let mut a = vec![0f32; pw * ph];
    for y in 0..ph {
        let gy = (y0 - 2 * r as i64 + y as i64).clamp(0, lb.h as i64 - 1) as usize;
        for x in 0..pw {
            let gx = (x0 - 2 * r as i64 + x as i64).clamp(0, lb.w as i64 - 1) as usize;
            a[y * pw + x] = (lb.best[gy * lb.w + gx] == id) as u8 as f32;
        }
    }
    let mut b = vec![0f32; pw * ph];
    let k = 1.0 / (2 * r + 1) as f32;
    for _ in 0..2 {
        for y in 0..ph {
            let row = &a[y * pw..(y + 1) * pw];
            let mut s: f32 = row[..r].iter().sum::<f32>() + row[0] * r as f32;
            for x in 0..pw {
                s += row[(x + r).min(pw - 1)];
                b[y * pw + x] = s * k;
                s -= row[x.saturating_sub(r)];
            }
        }
        for x in 0..pw {
            let mut s: f32 = (0..r).map(|y| b[y * pw + x]).sum::<f32>() + b[x] * r as f32;
            for y in 0..ph {
                s += b[(y + r).min(ph - 1) * pw + x];
                a[y * pw + x] = s * k;
                s -= b[y.saturating_sub(r) * pw + x];
            }
        }
    }
    (0..h).flat_map(|y| ((y + 2 * r) * pw + 2 * r..(y + 2 * r) * pw + 2 * r + w).map(|i| a[i]).collect::<Vec<_>>()).collect()
}

pub fn render(sc: &Scene, dsm: &Grid, res: f64, path: &Path, pr: &Progress, span: (f32, f32)) -> Result<(usize, usize)> {
    let col = balance(sc);
    // Trim to the part of the grid that holds data.
    let rows: Vec<usize> = (0..dsm.h).filter(|y| dsm.z[y * dsm.w..(y + 1) * dsm.w].iter().any(|z| !z.is_nan())).collect();
    let cols: Vec<usize> = (0..dsm.w).into_par_iter().filter(|x| (0..dsm.h).any(|y| !dsm.z[y * dsm.w + x].is_nan())).collect();
    anyhow::ensure!(!rows.is_empty() && !cols.is_empty(), "the surface model is empty");
    let (gx0, gy0) = (dsm.x0 + cols[0] as f64 * dsm.cell, dsm.y0 - rows[0] as f64 * dsm.cell);
    let w = (((cols[cols.len() - 1] + 1 - cols[0]) as f64 * dsm.cell) / res).ceil() as usize;
    let h = (((rows[rows.len() - 1] + 1 - rows[0]) as f64 * dsm.cell) / res).ceil() as usize;
    let lcell = (dsm.cell * 2.0).max(res * 6.0);
    let lb = label(sc, dsm, lcell);
    let geo = GeoTransform { x0: gx0 + sc.offset.x, y0: gy0 + sc.offset.y, dx: res, dy: res };
    let out = TiffWriter::create(path, w, h, 4, SampleType::U8, true, None, Some(geo), sc.crs.as_ref(), Compression::Deflate)?;
    let (nx, ny) = out.tiles();
    let big = sc.photos.iter().map(|p| p.meta.width * p.meta.height * 4).max().unwrap_or(1);
    let cap = ((memory_total() * 4 / 10) as usize / big).max(rayon::current_num_threads() * 3);
    let cache = Cache { sc, cap, map: Default::default(), decodes: Default::default() };
    // Neighbouring tiles share photos, so go back and forth along rows.
    let order: Vec<(usize, usize)> = (0..ny).flat_map(|y| (0..nx).map(move |x| (if y % 2 == 0 { x } else { nx - 1 - x }, y))).collect();
    let done = AtomicUsize::new(0);
    let wide = ((1.2 / lcell).round() as usize).clamp(2, 12);
    let next = AtomicUsize::new(0);
    let work = |_: usize| -> Result<()> {
        loop {
            let k = next.fetch_add(1, Ordering::Relaxed);
            let Some(&(tx, ty)) = order.get(k) else { return Ok(()) };
            let mut px = vec![0u8; TILE * TILE * 4];
            let (ox, oy) = (gx0 + (tx * TILE) as f64 * res, gy0 - (ty * TILE) as f64 * res);
            let lx0 = ((ox - dsm.x0) / lcell - 0.5).floor() as i64;
            let ly0 = ((dsm.y0 - oy) / lcell - 0.5).floor() as i64;
            let lw = (TILE as f64 * res / lcell).ceil() as usize + 3;
            let mut ids: Vec<u16> = vec![];
            for y in ly0 - 2 * wide as i64..ly0 + (lw + 2 * wide) as i64 {
                for x in lx0 - 2 * wide as i64..lx0 + (lw + 2 * wide) as i64 {
                    if x >= 0 && y >= 0 && (x as usize) < lb.w && (y as usize) < lb.h {
                        let i = lb.best[y as usize * lb.w + x as usize];
                        if i != NONE && !ids.contains(&i) {
                            ids.push(i);
                        }
                    }
                }
            }
            if !ids.is_empty() {
                let mut hz = vec![f32::NAN; TILE * TILE];
                let mut any = false;
                for (i, z) in hz.iter_mut().enumerate() {
                    let (x, y) = (ox + ((i % TILE) as f64 + 0.5) * res, oy - ((i / TILE) as f64 + 0.5) * res);
                    *z = dsm.sample(x, y);
                    any |= !z.is_nan();
                }
                if any {
                    let mut acc = vec![[0f32; 8]; TILE * TILE]; // low band rgb and weight, high band rgb and weight
                    for id in ids {
                        paint(sc, &col, &lb, &cache, id, &hz, (ox, oy, res), (lx0, ly0, lw), wide, dsm, &mut acc);
                    }
                    for (a, o) in acc.iter().zip(px.chunks_exact_mut(4)) {
                        if a[3] > 1e-4 {
                            for c in 0..3 {
                                let detail = if a[7] > 1e-4 { a[4 + c] / a[7] } else { 0.0 };
                                o[c] = (a[c] / a[3] + detail + 0.5).clamp(0.0, 255.0) as u8;
                            }
                            o[3] = 255;
                        }
                    }
                    if (tx + 1) * TILE > w || (ty + 1) * TILE > h {
                        for (i, o) in px.chunks_exact_mut(4).enumerate() {
                            if tx * TILE + i % TILE >= w || ty * TILE + i / TILE >= h {
                                o.fill(0);
                            }
                        }
                    }
                }
            }
            out.put_tile(tx, ty, &px)?;
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            if d % (order.len() / 10).max(1) == 0 {
                pr.at(span.0 + (span.1 - span.0) * d as f32 / order.len() as f32, format!("orthophoto {}%", d * 100 / order.len()));
            }
        }
    };
    (0..rayon::current_num_threads()).into_par_iter().with_max_len(1).try_for_each(work)?;
    out.finish()?;
    Ok((w, h))
}

#[allow(clippy::too_many_arguments)]
fn paint(
    sc: &Scene,
    col: &Colour,
    lb: &Labels,
    cache: &Cache,
    id: u16,
    hz: &[f32],
    (ox, oy, res): (f64, f64, f64),
    (lx0, ly0, lw): (i64, i64, usize),
    wide: usize,
    dsm: &Grid,
    acc: &mut [[f32; 8]],
) {
    let lo = feather(lb, id, lx0, ly0, lw, lw, wide);
    let hi = feather(lb, id, lx0, ly0, lw, lw, 1);
    if !lo.iter().any(|v| *v > 0.0) {
        return;
    }
    let i = id as usize;
    let (l, p) = (sc.lens(i), sc.recon.poses[i].unwrap());
    let mips = cache.get(i);
    let gain = col.gain[i];
    let fall = &col.fall[sc.group[i]];
    let long = l.long();
    let r2max = l.valid_r2();
    // Pick the photo resolution closest to the map's.
    let depth = (p.c.z - hz.iter().find(|z| !z.is_nan()).copied().unwrap_or(0.0) as f64).max(1.0);
    let zoom = res / (depth / (l.p[0] * long));
    let lvl = (zoom.log2() + 0.3).floor().clamp(0.0, 3.0) as usize;
    let (im, soft) = (&mips.lv[lvl], &mips.lv[(lvl + 4).min(5)]);
    let (ku, kv) = (im.w as f32 / l.width as f32, im.h as f32 / l.height as f32);
    let (su, sv) = (soft.w as f32 / l.width as f32, soft.h as f32 / l.height as f32);
    for y in 0..TILE {
        let gy = oy - (y as f64 + 0.5) * res;
        let ly = (dsm.y0 - gy) / lb.cell - 0.5 - ly0 as f64;
        let (iy, fy) = (ly as usize, ly.fract() as f32);
        for x in 0..TILE {
            let z = hz[y * TILE + x];
            if z.is_nan() {
                continue;
            }
            let gx = ox + (x as f64 + 0.5) * res;
            let lx = (gx - dsm.x0) / lb.cell - 0.5 - lx0 as f64;
            let (ix, fx) = (lx as usize, lx.fract() as f32);
            let k = iy * lw + ix;
            let mix = |a: &[f32]| (a[k] * (1.0 - fx) + a[k + 1] * fx) * (1.0 - fy) + (a[k + lw] * (1.0 - fx) + a[k + lw + 1] * fx) * fy;
            let wl = mix(&lo);
            if wl <= 0.0 {
                continue;
            }
            let q = p.cam(&V3::new(gx, gy, z as f64));
            if q.z <= 0.0 {
                continue;
            }
            let (a, b) = (q.x / q.z, q.y / q.z);
            if a * a + b * b > r2max {
                continue;
            }
            let n = l.distort(a, b);
            let px = l.to_pixel(n);
            if px.x < 1.0 || px.y < 1.0 || px.x > l.width as f64 - 1.0 || px.y > l.height as f64 - 1.0 {
                continue;
            }
            // Colour blends over a wide band, detail switches over a narrow one.
            let wh = mix(&hi);
            let r2 = n.norm_squared() as f32 * 4.0;
            let (u, v) = (px.x as f32, px.y as f32);
            let base = bilinear(soft, u * su - 0.5, v * sv - 0.5);
            let fine = if wh > 0.0 { bilinear(im, u * ku - 0.5, v * kv - 0.5) } else { base };
            let o = &mut acc[y * TILE + x];
            for c in 0..3 {
                let g = (gain[c] + fall[c][0] * r2 + fall[c][1] * r2 * r2).exp();
                o[c] += wl * g * base[c];
                o[4 + c] += wh * g * (fine[c] - base[c]);
            }
            o[3] += wl;
            o[7] += wh;
        }
    }
}
