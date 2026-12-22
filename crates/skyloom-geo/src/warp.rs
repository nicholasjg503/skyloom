//! Tile rendering support: a decoded-tile cache and approximate reprojection.
use crate::{crs::Transformer, tiff::Tiff};
use anyhow::Result;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

type Key = (u64, u32, u32);

/// Byte-bounded cache of decoded tiles shared by all requests.
pub struct TileCache {
    shards: Vec<Mutex<Shard>>,
    shard_cap: usize,
}

#[derive(Default)]
struct Shard {
    map: HashMap<Key, (Arc<Vec<u8>>, u64)>,
    bytes: usize,
    tick: u64,
}

impl TileCache {
    pub fn new(bytes: usize) -> Self {
        Self { shards: (0..16).map(|_| Default::default()).collect(), shard_cap: (bytes / 16).max(1 << 20) }
    }

    /// `id` identifies the open file.
    pub fn tile(&self, id: u64, t: &Tiff, level: usize, tx: usize, ty: usize) -> Result<Arc<Vec<u8>>> {
        let key = (id, level as u32, (ty * t.levels[level].tiles_x + tx) as u32);
        let shard = &self.shards[(id as usize ^ level ^ key.2 as usize) % 16];
        {
            let mut s = shard.lock().unwrap();
            s.tick += 1;
            let now = s.tick;
            if let Some(e) = s.map.get_mut(&key) {
                e.1 = now;
                return Ok(e.0.clone());
            }
        }
        let d = Arc::new(t.tile(level, tx, ty)?);
        let mut s = shard.lock().unwrap();
        s.tick += 1;
        let now = s.tick;
        s.bytes += d.len();
        if let Some(old) = s.map.insert(key, (d.clone(), now)) {
            s.bytes -= old.0.len();
        }
        while s.bytes > self.shard_cap && s.map.len() > 1 {
            let k = *s.map.iter().min_by_key(|e| e.1 .1).unwrap().0;
            if let Some(e) = s.map.remove(&k) {
                s.bytes -= e.0.len();
            }
        }
        Ok(d)
    }
}

/// Reads `size x size` output pixels covering `bounds` (in `to_src`'s source
/// CRS) from a raster. Returns interleaved f32 samples; NaN where there is no
/// data. The projection is evaluated on a coarse lattice and interpolated,
/// which is exact to far below a pixel at tile scale.
#[allow(clippy::too_many_arguments)]
pub fn render(
    cache: &TileCache,
    id: u64,
    t: &Tiff,
    to_src: &Transformer,
    bounds: [f64; 4],
    w: usize,
    h: usize,
    bilinear: bool,
) -> Result<Option<Vec<f32>>> {
    let Some(geo) = t.geo else { return Ok(None) };
    const N: usize = 9;
    let mut lattice = [[(0.0f64, 0.0f64); N]; N];
    for (j, row) in lattice.iter_mut().enumerate() {
        for (i, p) in row.iter_mut().enumerate() {
            let x = bounds[0] + (bounds[2] - bounds[0]) * i as f64 / (N - 1) as f64;
            let y = bounds[3] - (bounds[3] - bounds[1]) * j as f64 / (N - 1) as f64;
            let Some((sx, sy)) = to_src.xy(x, y) else { return Ok(None) };
            *p = geo.to_pixel(sx, sy);
        }
    }
    let (a, b, c) = (lattice[0][0], lattice[0][N - 1], lattice[N - 1][0]);
    let sx = ((b.0 - a.0).hypot(b.1 - a.1) / w as f64).max(1e-9);
    let sy = ((c.0 - a.0).hypot(c.1 - a.1) / h as f64).max(1e-9);
    let li = t.level_for(sx.min(sy));
    let l = &t.levels[li];
    let (fx, fy) = (l.width as f64 / t.width() as f64, l.height as f64 / t.height() as f64);
    let all = lattice.iter().flatten();
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for p in all {
        x0 = x0.min(p.0 * fx);
        x1 = x1.max(p.0 * fx);
        y0 = y0.min(p.1 * fy);
        y1 = y1.max(p.1 * fy);
    }
    if x1 < 0.0 || y1 < 0.0 || x0 > l.width as f64 || y0 > l.height as f64 {
        return Ok(None);
    }
    let clampi = |v: f64, n: usize| (v.max(0.0) as usize).min(n - 1);
    let (tx0, tx1) = (clampi(x0 - 1.0, l.width) / l.tile_w, clampi(x1 + 1.0, l.width) / l.tile_w);
    let (ty0, ty1) = (clampi(y0 - 1.0, l.height) / l.tile_h, clampi(y1 + 1.0, l.height) / l.tile_h);
    let tw = tx1 - tx0 + 1;
    let mut tiles = Vec::with_capacity(tw * (ty1 - ty0 + 1));
    for ty in ty0..=ty1 {
        for tx in tx0..=tx1 {
            tiles.push(cache.tile(id, t, li, tx, ty)?);
        }
    }
    let nb = t.bands;
    let nodata = t.nodata.map(|v| v as f32);
    // One source pixel; false if empty.
    let fetch = |x: i64, y: i64, out: &mut [f32]| -> bool {
        if x < 0 || y < 0 || x >= l.width as i64 || y >= l.height as i64 {
            return false;
        }
        let (x, y) = (x as usize, y as usize);
        let tile = &tiles[(y / l.tile_h - ty0) * tw + x / l.tile_w - tx0];
        let i = ((y % l.tile_h) * l.tile_w + x % l.tile_w) * nb;
        for b in 0..nb {
            out[b] = t.sample.get(tile, i + b);
        }
        if let Some(a) = t.alpha {
            return out[a] > 0.0;
        }
        match nodata {
            Some(nd) => out[..nb].iter().any(|v| *v != nd && v.is_finite()),
            None => out[..nb].iter().all(|v| v.is_finite()),
        }
    };
    let mut out = vec![f32::NAN; w * h * nb];
    let mut any = false;
    let mut s = vec![0f32; nb];
    let mut acc = vec![0f32; nb];
    for y in 0..h {
        let gv = (y as f64 + 0.5) / h as f64 * (N - 1) as f64;
        let j = (gv as usize).min(N - 2);
        let v = gv - j as f64;
        for x in 0..w {
            let gu = (x as f64 + 0.5) / w as f64 * (N - 1) as f64;
            let i = (gu as usize).min(N - 2);
            let u = gu - i as f64;
            let (p, q, r, z) = (lattice[j][i], lattice[j][i + 1], lattice[j + 1][i], lattice[j + 1][i + 1]);
            let f = |a: f64, b: f64, c: f64, d: f64| (a * (1.0 - u) + b * u) * (1.0 - v) + (c * (1.0 - u) + d * u) * v;
            let px = f(p.0, q.0, r.0, z.0) * fx;
            let py = f(p.1, q.1, r.1, z.1) * fy;
            let o = (y * w + x) * nb;
            // Validity follows the nearest pixel so edges stay crisp.
            if !fetch(px.floor() as i64, py.floor() as i64, &mut s) {
                continue;
            }
            any = true;
            if !bilinear {
                out[o..o + nb].copy_from_slice(&s);
                continue;
            }
            let (bx, by) = ((px - 0.5).floor(), (py - 0.5).floor());
            let (wx, wy) = ((px - 0.5 - bx) as f32, (py - 0.5 - by) as f32);
            acc.fill(0.0);
            let mut ws = 0.0;
            for (dx, dy, k) in [(0, 0, (1.0 - wx) * (1.0 - wy)), (1, 0, wx * (1.0 - wy)), (0, 1, (1.0 - wx) * wy), (1, 1, wx * wy)] {
                if k > 0.0 && fetch(bx as i64 + dx, by as i64 + dy, &mut s) {
                    ws += k;
                    for b in 0..nb {
                        acc[b] += k * s[b];
                    }
                }
            }
            for b in 0..nb {
                out[o + b] = acc[b] / ws.max(1e-9);
            }
        }
    }
    Ok(any.then_some(out))
}
