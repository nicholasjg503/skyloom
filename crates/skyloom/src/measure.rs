//! Volumes, height profiles and contour lines from elevation models.
use anyhow::{bail, ensure, Result};
use rayon::prelude::*;
use serde_json::{json, Value};
use skyloom_geo::{Crs, Tiff, Transformer};
use std::collections::HashMap;

fn ring(area: &Value) -> Result<Vec<(f64, f64)>> {
    let g = if area["type"] == "Feature" { &area["geometry"] } else { area };
    let r = &g["coordinates"][0];
    let mut v: Vec<(f64, f64)> = r.as_array().into_iter().flatten().filter_map(|p| Some((p[0].as_f64()?, p[1].as_f64()?))).collect();
    if v.len() > 1 && v[0] == v[v.len() - 1] {
        v.pop();
    }
    ensure!(g["type"] == "Polygon" && v.len() >= 3 && v.len() < 5000, "Draw an area with at least 3 corners");
    Ok(v)
}

fn grid(t: &Tiff) -> Result<(skyloom_geo::GeoTransform, &Crs)> {
    match (t.geo, &t.crs) {
        (Some(g), Some(c)) if !c.is_geographic() => Ok((g, c)),
        _ => bail!("The elevation model has no metric coordinate system"),
    }
}

fn inside(r: &[(f64, f64)], x: f64, y: f64) -> bool {
    let mut c = false;
    let mut j = r.len() - 1;
    for i in 0..r.len() {
        if (r[i].1 > y) != (r[j].1 > y) && x < (r[j].0 - r[i].0) * (y - r[i].1) / (r[j].1 - r[i].1) + r[i].0 {
            c = !c;
        }
        j = i;
    }
    c
}

struct Win {
    x0: i64,
    y0: i64,
    w: usize,
    h: usize,
    z: Vec<f32>,
    level: usize,
    k: f64,
}

/// Heights around a pixel-space box, from a level that keeps it affordable.
fn window(t: &Tiff, b: [f64; 4], max: f64) -> Result<Win> {
    let scale = (((b[2] - b[0]) * (b[3] - b[1])) / max).sqrt().max(1.0);
    let level = (0..t.levels.len()).find(|&i| t.width() as f64 / t.levels[i].width as f64 >= scale * 0.99).unwrap_or(t.levels.len() - 1);
    let k = t.levels[level].width as f64 / t.width() as f64;
    let (x0, y0) = ((b[0] * k).floor() as i64 - 1, (b[1] * k).floor() as i64 - 1);
    let (w, h) = (((b[2] * k).ceil() as i64 + 2 - x0) as usize, ((b[3] * k).ceil() as i64 + 2 - y0) as usize);
    let (x0, y0) = (x0.max(0), y0.max(0));
    let w = w.min((t.levels[level].width as i64 - x0).max(0) as usize);
    let h = h.min((t.levels[level].height as i64 - y0).max(0) as usize);
    ensure!(w > 0 && h > 0, "The drawing lies outside this map");
    ensure!(w * h < 200_000_000, "The area is too large");
    let mut z = t.window(level, x0, y0, w, h)?;
    let nd = t.nodata.map(|v| v as f32);
    z.iter_mut().for_each(|v| {
        if Some(*v) == nd {
            *v = f32::NAN
        }
    });
    Ok(Win { x0, y0, w, h, z, level, k })
}

impl Win {
    /// Bilinear height at a full-resolution pixel position.
    fn at(&self, px: f64, py: f64) -> f32 {
        let (u, v) = (px * self.k - 0.5 - self.x0 as f64, py * self.k - 0.5 - self.y0 as f64);
        let (x, y) = (u.floor(), v.floor());
        let get = |x: f64, y: f64| {
            if x < 0.0 || y < 0.0 || x >= self.w as f64 || y >= self.h as f64 { f32::NAN } else { self.z[y as usize * self.w + x as usize] }
        };
        let (fx, fy) = ((u - x) as f32, (v - y) as f32);
        let r = (get(x, y) * (1.0 - fx) + get(x + 1.0, y) * fx) * (1.0 - fy) + (get(x, y + 1.0) * (1.0 - fx) + get(x + 1.0, y + 1.0) * fx) * fy;
        if r.is_nan() { get(u.round(), v.round()) } else { r }
    }
}

/// Cut and fill against a base surface derived from the outline.
pub fn volume(t: &Tiff, area: &Value, base: &str) -> Result<Value> {
    let (g, crs) = grid(t)?;
    let tr = Transformer::new(&Crs::wgs84(), crs);
    let r: Vec<(f64, f64)> = ring(area)?.iter().filter_map(|p| tr.xy(p.0, p.1)).collect();
    ensure!(r.len() >= 3, "The area could not be converted");
    let px: Vec<(f64, f64)> = r.iter().map(|p| g.to_pixel(p.0, p.1)).collect();
    let b = px.iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |a, p| [a[0].min(p.0), a[1].min(p.1), a[2].max(p.0), a[3].max(p.1)]);
    let win = window(t, b, 16e6)?;
    // Heights along the outline.
    let mut edge: Vec<(f64, f64, f64)> = vec![];
    for i in 0..px.len() {
        let (p, q) = (px[i], px[(i + 1) % px.len()]);
        let n = ((q.0 - p.0).hypot(q.1 - p.1) * win.k).ceil().clamp(1.0, 2000.0) as usize;
        for s in 0..n {
            let f = s as f64 / n as f64;
            let (x, y) = (p.0 + (q.0 - p.0) * f, p.1 + (q.1 - p.1) * f);
            let z = win.at(x, y);
            if !z.is_nan() {
                edge.push((x, y, z as f64));
            }
        }
    }
    ensure!(edge.len() >= 3, "There is no elevation data along the outline");
    let mean = |f: &dyn Fn(&(f64, f64, f64)) -> f64| edge.iter().map(f).sum::<f64>() / edge.len() as f64;
    let (mx, my, mz) = (mean(&|p| p.0), mean(&|p| p.1), mean(&|p| p.2));
    let plane: (f64, f64, f64) = match base {
        "lowest" => (0.0, 0.0, edge.iter().map(|p| p.2).fold(f64::MAX, f64::min)),
        "average" => (0.0, 0.0, mz),
        "plane" | "" => {
            let s = |f: &dyn Fn(f64, f64, f64) -> f64| edge.iter().map(|p| f(p.0 - mx, p.1 - my, p.2 - mz)).sum::<f64>();
            let (xx, xy, yy, xz, yz) = (s(&|x, _, _| x * x), s(&|x, y, _| x * y), s(&|_, y, _| y * y), s(&|x, _, z| x * z), s(&|_, y, z| y * z));
            let d = xx * yy - xy * xy;
            if d.abs() < 1e-9 { (0.0, 0.0, mz) } else { ((xz * yy - yz * xy) / d, (yz * xx - xz * xy) / d, mz) }
        }
        other => bail!("Unknown base surface '{other}'"),
    };
    let cell = g.dx * g.dy / (win.k * win.k);
    let (cut, fill, n, miss) = (0..win.h)
        .into_par_iter()
        .map(|y| {
            let (mut cut, mut fill, mut n, mut miss) = (0.0f64, 0.0f64, 0usize, 0usize);
            for x in 0..win.w {
                let (fx, fy) = (((x as i64 + win.x0) as f64 + 0.5) / win.k, ((y as i64 + win.y0) as f64 + 0.5) / win.k);
                if !inside(&px, fx, fy) {
                    continue;
                }
                let z = win.z[y * win.w + x];
                if z.is_nan() {
                    miss += 1;
                    continue;
                }
                n += 1;
                let d = z as f64 - (plane.2 + plane.0 * (fx - mx) + plane.1 * (fy - my));
                if d > 0.0 { cut += d } else { fill -= d }
            }
            (cut, fill, n, miss)
        })
        .reduce(|| (0.0, 0.0, 0, 0), |a, b| (a.0 + b.0, a.1 + b.1, a.2 + b.2, a.3 + b.3));
    ensure!(n > 0, "There is no elevation data in this area");
    let _ = win.level;
    Ok(json!({"above": cut * cell, "below": fill * cell, "net": (cut - fill) * cell, "area": n as f64 * cell,
        "missing_area": miss as f64 * cell, "base": if base.is_empty() { "plane" } else { base }}))
}

pub fn profile(surfaces: &[(&str, &Tiff)], line: &Value) -> Result<Value> {
    let pts: Vec<(f64, f64)> = line.as_array().into_iter().flatten().filter_map(|p| Some((p[0].as_f64()?, p[1].as_f64()?))).collect();
    ensure!(pts.len() >= 2 && pts.len() < 1000, "Draw a line with at least 2 points");
    let mut out = serde_json::Map::new();
    let mut dist = vec![];
    for (name, t) in surfaces {
        let (g, crs) = grid(t)?;
        let tr = Transformer::new(&Crs::wgs84(), crs);
        let w: Vec<(f64, f64)> = pts.iter().filter_map(|p| tr.xy(p.0, p.1)).collect();
        ensure!(w.len() == pts.len(), "The line could not be converted");
        let len: f64 = w.windows(2).map(|s| (s[1].0 - s[0].0).hypot(s[1].1 - s[0].1)).sum();
        let step = (len / 600.0).max(g.dx);
        let mut samples = vec![];
        let mut d0 = 0.0;
        for s in w.windows(2) {
            let l = (s[1].0 - s[0].0).hypot(s[1].1 - s[0].1);
            let n = (l / step).ceil().max(1.0) as usize;
            for i in 0..n {
                let f = i as f64 / n as f64;
                samples.push((d0 + l * f, s[0].0 + (s[1].0 - s[0].0) * f, s[0].1 + (s[1].1 - s[0].1) * f));
            }
            d0 += l;
        }
        samples.push((d0, w[w.len() - 1].0, w[w.len() - 1].1));
        let px: Vec<(f64, f64)> = samples.iter().map(|p| g.to_pixel(p.1, p.2)).collect();
        let b = px.iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |a, p| [a[0].min(p.0), a[1].min(p.1), a[2].max(p.0), a[3].max(p.1)]);
        let win = window(t, b, 16e6)?;
        let z: Vec<Option<f32>> = px.iter().map(|p| Some(win.at(p.0, p.1)).filter(|z| !z.is_nan())).collect();
        dist = samples.iter().map(|s| s.0).collect();
        out.insert(name.to_string(), json!(z));
    }
    out.insert("distance".into(), json!(dist));
    Ok(Value::Object(out))
}

/// Contour lines as GeoJSON, from a grid of at most about four million cells.
pub fn contours(t: &Tiff, interval: f64, out: Option<&Crs>) -> Result<Value> {
    ensure!((0.05..=1000.0).contains(&interval), "The interval must be between 0.05 and 1000 m");
    let (g, crs) = grid(t)?;
    let win = window(t, [0.0, 0.0, t.width() as f64, t.height() as f64], 4e6)?;
    let (w, h) = (win.w, win.h);
    // Light smoothing removes pixel jitter from the lines.
    let mut z = win.z.clone();
    for _ in 0..2 {
        let s = z.clone();
        z.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            for x in 1..w - 1 {
                if y > 0 && y + 1 < h {
                    let v = 0.2 * (s[y * w + x] + s[y * w + x - 1] + s[y * w + x + 1] + s[(y - 1) * w + x] + s[(y + 1) * w + x]);
                    if !v.is_nan() {
                        row[x] = v;
                    }
                }
            }
        });
    }
    let (lo, hi) = z.iter().filter(|v| !v.is_nan()).fold((f32::MAX, f32::MIN), |a, v| (a.0.min(*v), a.1.max(*v)));
    ensure!(lo <= hi, "The elevation model is empty");
    let (k0, k1) = ((lo as f64 / interval).ceil() as i64, (hi as f64 / interval).floor() as i64);
    ensure!(k1 - k0 < 2000, "That interval gives too many lines. Choose a larger one.");
    let wgs = Crs::wgs84();
    let tr = Transformer::new(crs, out.unwrap_or(&wgs));
    let feats: Vec<Value> = (k0..=k1)
        .into_par_iter()
        .flat_map_iter(|k| {
            let v = (k as f64 * interval) as f32 + 1e-5;
            let lines = trace(&z, w, h, v);
            let tr = tr.clone();
            let win = &win;
            lines.into_iter().filter(|l| l.len() >= 8).map(move |l| {
                let c: Vec<[f64; 2]> = simplify(&l, 0.35)
                    .iter()
                    .filter_map(|p| {
                        let (x, y) = g.to_world((p.0 as f64 + 0.5 + win.x0 as f64) / win.k, (p.1 as f64 + 0.5 + win.y0 as f64) / win.k);
                        tr.xy(x, y).map(|q| [q.0, q.1])
                    })
                    .collect();
                json!({"type": "Feature", "properties": {"level": (k as f64 * interval * 1000.0).round() / 1000.0}, "geometry": {"type": "LineString", "coordinates": c}})
            })
        })
        .collect();
    let mut v = json!({"type": "FeatureCollection", "features": feats});
    if let Some(e) = out.and_then(|c| c.epsg) {
        // Not in the current GeoJSON standard, but it is what GIS programs read.
        v["crs"] = json!({"type": "name", "properties": {"name": format!("urn:ogc:def:crs:EPSG::{e}")}});
    }
    Ok(v)
}

/// Marching squares; crossings are keyed by grid edge and joined into lines.
fn trace(z: &[f32], w: usize, h: usize, v: f32) -> Vec<Vec<(f32, f32)>> {
    // Edge ids: 2*cell for the edge to the right, 2*cell+1 for the edge down.
    let mut link: HashMap<u32, [u32; 2]> = HashMap::new();
    let mut add = |a: u32, b: u32| {
        for (p, q) in [(a, b), (b, a)] {
            let e = link.entry(p).or_insert([u32::MAX; 2]);
            if e[0] == u32::MAX { e[0] = q } else { e[1] = q }
        }
    };
    for y in 0..h - 1 {
        for x in 0..w - 1 {
            let i = y * w + x;
            let q = [z[i], z[i + 1], z[i + w + 1], z[i + w]];
            if q.iter().any(|v| v.is_nan()) {
                continue;
            }
            let m = q.iter().enumerate().fold(0, |m, (b, z)| m | ((*z > v) as usize) << b);
            if m == 0 || m == 15 {
                continue;
            }
            let i = i as u32;
            let (top, right, bottom, left) = (2 * i, 2 * (i + 1) + 1, 2 * (i + w as u32), 2 * i + 1);
            match m {
                1 | 14 => add(left, top),
                2 | 13 => add(top, right),
                4 | 11 => add(right, bottom),
                8 | 7 => add(bottom, left),
                3 | 12 => add(left, right),
                6 | 9 => add(top, bottom),
                _ => {
                    // Saddle: the cell average decides which corners connect.
                    let high = q.iter().sum::<f32>() / 4.0 > v;
                    if (m == 5) == high {
                        add(top, right);
                        add(bottom, left);
                    } else {
                        add(left, top);
                        add(right, bottom);
                    }
                }
            }
        }
    }
    let point = |e: u32| -> (f32, f32) {
        let i = (e / 2) as usize;
        let j = if e % 2 == 0 { i + 1 } else { i + w };
        let f = ((v - z[i]) / (z[j] - z[i])).clamp(0.0, 1.0);
        let (x, y) = ((i % w) as f32, (i / w) as f32);
        if e % 2 == 0 { (x + f, y) } else { (x, y + f) }
    };
    let mut keys: Vec<u32> = link.keys().copied().collect();
    // Open ends first so that they become whole lines, then loops.
    keys.sort_unstable_by_key(|k| (link[k][1] != u32::MAX, *k));
    let mut done = std::collections::HashSet::new();
    let mut out = vec![];
    for k in keys {
        if !done.insert(k) {
            continue;
        }
        let mut l = vec![point(k)];
        let mut cur = k;
        while let Some(n) = link[&cur].iter().copied().find(|n| *n != u32::MAX && !done.contains(n)) {
            done.insert(n);
            l.push(point(n));
            cur = n;
        }
        if l.len() > 2 && link[&cur].contains(&k) {
            l.push(l[0]);
        }
        out.push(l);
    }
    out
}

/// Douglas-Peucker.
fn simplify(p: &[(f32, f32)], tol: f32) -> Vec<(f32, f32)> {
    let mut keep = vec![false; p.len()];
    keep[0] = true;
    keep[p.len() - 1] = true;
    let mut st = vec![(0, p.len() - 1)];
    while let Some((a, b)) = st.pop() {
        if b <= a + 1 {
            continue;
        }
        let (dx, dy) = (p[b].0 - p[a].0, p[b].1 - p[a].1);
        let l = dx.hypot(dy);
        let d = |i: usize| {
            let (ex, ey) = (p[i].0 - p[a].0, p[i].1 - p[a].1);
            if l < 1e-6 { ex.hypot(ey) } else { (dx * ey - dy * ex).abs() / l }
        };
        let m = (a + 1..b).max_by(|&i, &j| d(i).total_cmp(&d(j))).unwrap();
        if d(m) > tol {
            keep[m] = true;
            st.push((a, m));
            st.push((m, b));
        }
    }
    p.iter().zip(keep).filter(|k| k.1).map(|k| *k.0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyloom_geo::{tiff::write_f32, GeoTransform};

    /// A 10 m wide, 3 m high square block on sloping ground.
    fn model(name: &str) -> (Tiff, Transformer, std::path::PathBuf) {
        let crs = Crs::from_epsg(32617).unwrap();
        let geo = GeoTransform { x0: 437000.0, y0: 4572100.0, dx: 0.1, dy: 0.1 };
        let z: Vec<f32> = (0..1000 * 1000)
            .map(|i| {
                let (x, y) = ((i % 1000) as f32 * 0.1, (i / 1000) as f32 * 0.1);
                100.0 + x * 0.05 + if (40.0..50.0).contains(&x) && (40.0..50.0).contains(&y) { 3.0 } else { 0.0 }
            })
            .collect();
        let p = std::env::temp_dir().join(format!("skyloom-m-{}-{name}.tif", std::process::id()));
        write_f32(&p, &z, 1000, 1000, -9999.0, geo, Some(&crs)).unwrap();
        (Tiff::open(&p).unwrap(), Transformer::new(&crs, &Crs::wgs84()), p)
    }

    #[test]
    fn volume_of_a_block() {
        let (t, tr, p) = model("v");
        let c: Vec<Value> = [(30.0, 30.0), (60.0, 30.0), (60.0, 60.0), (30.0, 60.0)]
            .iter()
            .map(|(x, y)| tr.xy(437000.0 + x, 4572100.0 - y).unwrap())
            .map(|q| json!([q.0, q.1]))
            .collect();
        let v = volume(&t, &json!({"type": "Polygon", "coordinates": [c]}), "plane").unwrap();
        assert!((v["above"].as_f64().unwrap() - 300.0).abs() < 4.0, "{v}");
        assert!((v["area"].as_f64().unwrap() - 900.0).abs() < 5.0, "{v}");
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn contours_follow_the_slope() {
        let (t, _, p) = model("c");
        let c = contours(&t, 1.0, Some(&Crs::from_epsg(32617).unwrap())).unwrap();
        // 102 m lies at x = 40 m on the bare slope.
        let f = c["features"].as_array().unwrap().iter().find(|f| f["properties"]["level"] == 101.0).unwrap();
        for q in f["geometry"]["coordinates"].as_array().unwrap() {
            assert!((q[0].as_f64().unwrap() - 437020.0).abs() < 0.3, "{q}");
        }
        std::fs::remove_file(p).ok();
    }
}
