//! Map tiles, statistics and exports, rendered straight from GeoTIFFs.
use crate::formula::{Formula, PRESETS};
use anyhow::{bail, ensure, Result};
use rayon::prelude::*;
use serde::Deserialize;
use serde_json::{json, Value};
use skyloom_geo::{
    tiff::TILE,
    warp::{render, TileCache},
    Compression, Crs, GeoTransform, SampleType, Tiff, TiffWriter, Transformer,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

type Open = (SystemTime, u64, Arc<Tiff>);

pub struct Rasters {
    open: Mutex<(HashMap<PathBuf, Open>, u64)>,
    pub cache: TileCache,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub struct Style {
    pub formula: Option<String>,
    pub color_map: Option<String>,
    /// "min,max"
    pub rescale: Option<String>,
    /// Vertical exaggeration; 0 or absent for none.
    pub hillshade: Option<String>,
    pub size: Option<usize>,
}

const MERC: f64 = 20037508.342789244;

/// Colour stops, evenly spaced.
pub const RAMPS: &[(&str, &[u32])] = &[
    ("terrain", &[0x2b5f75, 0x4f9a8a, 0x9cc48a, 0xe6dfa6, 0xd2a96b, 0xa8714a, 0xf4efe9]),
    ("viridis", &[0x440154, 0x46327e, 0x365c8d, 0x277f8e, 0x1fa187, 0x4ac16d, 0xa0da39, 0xfde725]),
    ("magma", &[0x000004, 0x221150, 0x5f187f, 0x982d80, 0xd3436e, 0xf8765c, 0xfebb81, 0xfcfdbf]),
    ("vigour", &[0x8c2d19, 0xd66a3a, 0xf3c26b, 0xf5efb5, 0xb7d77a, 0x5fae4e, 0x176d3a]),
    ("spectrum", &[0x3b4cc0, 0x3f9bd8, 0x55d6b0, 0xb6e354, 0xf7c93c, 0xef7c2e, 0xb5182b]),
    ("difference", &[0x2166ac, 0x67a9cf, 0xd1e5f0, 0xf7f7f7, 0xfddbc7, 0xef8a62, 0xb2182b]),
    ("greys", &[0x111111, 0xf5f5f5]),
];

fn lut(name: &str) -> Vec<[u8; 3]> {
    let s = RAMPS.iter().find(|r| r.0 == name).unwrap_or(&RAMPS[1]).1;
    (0..256)
        .map(|i| {
            let t = i as f32 / 255.0 * (s.len() - 1) as f32;
            let k = (t as usize).min(s.len() - 2);
            let f = t - k as f32;
            [16, 8, 0].map(|b| {
                let (a, c) = ((s[k] >> b & 255) as f32, (s[k + 1] >> b & 255) as f32);
                (a + (c - a) * f + 0.5) as u8
            })
        })
        .collect()
}

pub struct Prepared {
    formula: Option<Formula>,
    lut: Vec<[u8; 3]>,
    range: (f32, f32),
    shade: f32,
    /// Raw values are shown as they are.
    plain: bool,
}

impl Style {
    fn range(&self) -> Result<Option<(f32, f32)>> {
        let Some(r) = self.rescale.as_deref().filter(|s| !s.is_empty()) else { return Ok(None) };
        let v: Vec<f32> = r.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        ensure!(v.len() == 2 && v.iter().all(|x| x.is_finite()), "rescale must be two numbers: min,max");
        Ok(Some((v[0], if v[1] == v[0] { v[0] + 1e-6 } else { v[1] })))
    }
}

pub fn colour_bands(t: &Tiff) -> usize {
    t.bands - t.alpha.is_some() as usize
}

impl Rasters {
    pub fn new(bytes: usize) -> Self {
        Self { open: Default::default(), cache: TileCache::new(bytes) }
    }

    pub fn get(&self, p: &Path) -> Result<(u64, Arc<Tiff>)> {
        let m = std::fs::metadata(p)?.modified()?;
        let mut g = self.open.lock().unwrap();
        if let Some((t, id, f)) = g.0.get(p) {
            if *t == m {
                return Ok((*id, f.clone()));
            }
        }
        let f = Arc::new(Tiff::open(p)?);
        g.1 += 1;
        let id = g.1;
        if g.0.len() > 200 {
            g.0.clear();
        }
        g.0.insert(p.to_path_buf(), (m, id, f.clone()));
        Ok((id, f))
    }

    pub fn prepare(&self, t: &Tiff, st: &Style) -> Result<Prepared> {
        let nb = colour_bands(t);
        let formula = st.formula.as_deref().filter(|f| !f.is_empty()).map(|f| Formula::parse(f, nb)).transpose()?;
        let single = formula.is_some() || nb < 3;
        let plain = !single && t.sample == SampleType::U8 && st.rescale.as_deref().unwrap_or("").is_empty();
        let range = match st.range()? {
            Some(r) => r,
            None if plain => (0.0, 255.0),
            None => {
                let s = self.sample(t, formula.as_ref())?;
                (pick(&s, 0.02), pick(&s, 0.98).max(pick(&s, 0.02) + 1e-6))
            }
        };
        let name = st.color_map.as_deref().filter(|c| !c.is_empty()).unwrap_or(if formula.is_some() { "vigour" } else { "terrain" });
        let shade = st.hillshade.as_deref().and_then(|h| h.parse::<f32>().ok()).filter(|h| h.is_finite()).unwrap_or(0.0).clamp(0.0, 50.0);
        Ok(Prepared { formula, lut: lut(name), range, shade: if nb < 3 { shade } else { 0.0 }, plain })
    }

    /// Sorted values from a small overview.
    fn sample(&self, t: &Tiff, f: Option<&Formula>) -> Result<Vec<f32>> {
        let l = (0..t.levels.len()).find(|&i| t.levels[i].width.max(t.levels[i].height) <= 1024).unwrap_or(t.levels.len() - 1);
        let lv = &t.levels[l];
        // Files without overviews: look at the middle rather than everything.
        let (w, h) = (lv.width.min(2048), lv.height.min(2048));
        let d = t.window(l, (lv.width - w) as i64 / 2, (lv.height - h) as i64 / 2, w, h)?;
        let nd = t.nodata.map(|v| v as f32);
        let mut v: Vec<f32> = d
            .chunks_exact(t.bands)
            .filter(|p| t.alpha.is_none_or(|a| p[a] > 0.0) && nd != Some(p[0]))
            .map(|p| f.map_or(p[0], |f| f.eval(p)))
            .filter(|v| v.is_finite())
            .collect();
        v.sort_by(f32::total_cmp);
        Ok(v)
    }

    pub fn metadata(&self, p: &Path, st: &Style) -> Result<Value> {
        let (_, t) = self.get(p)?;
        let nb = colour_bands(&t);
        let f = st.formula.as_deref().filter(|f| !f.is_empty()).map(|f| Formula::parse(f, nb)).transpose()?;
        let v = self.sample(&t, f.as_ref())?;
        let (lo, hi) = (pick(&v, 0.0), pick(&v, 1.0));
        let mut hist = vec![0u32; 64];
        for x in &v {
            hist[(((x - lo) / (hi - lo).max(1e-9)) * 63.99) as usize & 63] += 1;
        }
        let mean = v.iter().map(|x| *x as f64).sum::<f64>() / v.len().max(1) as f64;
        let (minz, maxz) = zooms(&t);
        Ok(json!({
            "bounds": wgs_bounds(&t), "minzoom": minz, "maxzoom": maxz, "bands": nb, "epsg": t.crs.as_ref().and_then(|c| c.epsg),
            "resolution": t.geo.map(|g| g.dx), "width": t.width(), "height": t.height(),
            "statistics": {"1": {"min": lo, "max": hi, "mean": mean, "percentiles": [pick(&v, 0.02), pick(&v, 0.98)], "histogram": hist}},
            "color_maps": RAMPS.iter().map(|r| json!({"key": r.0, "colors": r.1.iter().map(|c| format!("#{c:06x}")).collect::<Vec<_>>()})).collect::<Vec<_>>(),
            "algorithms": PRESETS.iter().filter(|p| !p.3 || nb > 3).filter(|p| nb >= 3 && (nb > 4 || !p.1.contains('E')))
                .map(|p| json!({"id": p.0, "expr": p.1, "help": p.2})).collect::<Vec<_>>(),
        }))
    }

    /// A web-mercator tile as (bytes, content type); None if empty.
    pub fn tile(&self, p: &Path, z: u32, x: u32, y: u32, st: &Style) -> Result<Option<(Vec<u8>, &'static str)>> {
        ensure!(z <= 30 && x < 1 << z && y < 1 << z, "no such tile");
        let (id, t) = self.get(p)?;
        let Some(crs) = &t.crs else { bail!("The file has no coordinate system") };
        let size = st.size.unwrap_or(256).clamp(64, 1024);
        let span = 2.0 * MERC / (1u64 << z) as f64;
        let b = [x as f64 * span - MERC, MERC - (y + 1) as f64 * span, (x + 1) as f64 * span - MERC, MERC - y as f64 * span];
        let pr = self.prepare(&t, st)?;
        // True metres per pixel, for hillshading.
        let lat = (1.0 / ((b[1] + b[3]) / 2.0 / 6378137.0).cosh()).max(0.05);
        let to = Transformer::new(&Crs::web_mercator(), crs);
        let Some(px) = self.draw(id, &t, &to, b, size, size, span / size as f64 * lat, &pr)? else { return Ok(None) };
        encode_auto(&px, size, size).map(Some)
    }

    /// Coloured RGBA pixels of an area.
    #[allow(clippy::too_many_arguments)]
    fn draw(&self, id: u64, t: &Tiff, to: &Transformer, b: [f64; 4], w: usize, h: usize, metres: f64, pr: &Prepared) -> Result<Option<Vec<u8>>> {
        // One extra pixel all round so that shading has no seams.
        let m = (pr.shade > 0.0) as usize;
        let (px, py) = ((b[2] - b[0]) / w as f64 * m as f64, (b[3] - b[1]) / h as f64 * m as f64);
        let (rw, rh) = (w + 2 * m, h + 2 * m);
        let Some(d) = render(&self.cache, id, t, to, [b[0] - px, b[1] - py, b[2] + px, b[3] + py], rw, rh, true)? else { return Ok(None) };
        let nb = t.bands;
        let (lo, hi) = pr.range;
        let k = 255.0 / (hi - lo);
        let mut out = vec![0u8; w * h * 4];
        let rgb = colour_bands(t) >= 3 && pr.formula.is_none();
        for y in 0..h {
            for x in 0..w {
                let i = (y + m) * rw + x + m;
                let s = &d[i * nb..(i + 1) * nb];
                if s[0].is_nan() {
                    continue;
                }
                let o = &mut out[(y * w + x) * 4..(y * w + x) * 4 + 4];
                if rgb {
                    for c in 0..3 {
                        o[c] = if pr.plain { (s[c] + 0.5) as u8 } else { ((s[c] - lo) * k).clamp(0.0, 255.0) as u8 };
                    }
                } else {
                    let v = pr.formula.as_ref().map_or(s[0], |f| f.eval(s));
                    if v.is_nan() {
                        continue;
                    }
                    let c = pr.lut[((v - lo) * k).clamp(0.0, 255.0) as usize];
                    let l = if m == 1 {
                        let g = |j: usize| if d[j * nb].is_nan() { s[0] } else { d[j * nb] };
                        let e = pr.shade / (2.0 * metres as f32);
                        let (gx, gy) = ((g(i + 1) - g(i - 1)) * e, (g(i + rw) - g(i - rw)) * e);
                        // Light from the north-west at 45 degrees.
                        ((1.0 + 0.7071 * gx + 0.7071 * gy) / (1.0 + gx * gx + gy * gy).sqrt() * 0.7071 / 0.7071).clamp(0.0, 1.6)
                    } else {
                        1.0
                    };
                    for j in 0..3 {
                        o[j] = (c[j] as f32 * (0.25 + 0.75 * l)).min(255.0) as u8;
                    }
                }
                o[3] = 255;
            }
        }
        Ok(Some(out))
    }

    pub fn thumbnail(&self, p: &Path, size: usize) -> Result<(Vec<u8>, &'static str)> {
        let (id, t) = self.get(p)?;
        let (Some(b), Some(crs)) = (t.bounds(), &t.crs) else { bail!("The file has no position") };
        let r = size as f64 / (b[2] - b[0]).max(b[3] - b[1]);
        let (w, h) = ((((b[2] - b[0]) * r) as usize).max(1), (((b[3] - b[1]) * r) as usize).max(1));
        let pr = self.prepare(&t, &Style::default())?;
        let px = self.draw(id, &t, &Transformer::new(crs, crs), b, w, h, 1.0, &pr)?.unwrap_or(vec![0; w * h * 4]);
        encode_auto(&px, w, h)
    }

    /// Writes a copy in another CRS and/or with colours applied.
    pub fn export(&self, src: &Path, dst: &Path, format: &str, epsg: Option<u32>, st: &Style) -> Result<()> {
        let (id, t) = self.get(src)?;
        let Some(crs) = &t.crs else { bail!("The file has no coordinate system") };
        let out = epsg.map(Crs::from_epsg).transpose()?.unwrap_or_else(|| crs.clone());
        let fwd = Transformer::new(crs, &out);
        let inv = Transformer::new(&out, crs);
        let sb = t.bounds().ok_or_else(|| anyhow::anyhow!("The file has no position"))?;
        let Some(b) = fwd.bounds(sb) else { bail!("This map lies outside the area EPSG:{} covers", epsg.unwrap_or(0)) };
        // Keep the ground resolution.
        let same = out.same_as(crs);
        let (w, h) = if same {
            (t.width(), t.height())
        } else {
            let mid = (sb[0] + (sb[2] - sb[0]) / 2.0, sb[1] + (sb[3] - sb[1]) / 2.0);
            let g = t.geo.unwrap();
            let step = 100.0 * g.dx;
            let q = |x, y| fwd.xy(x, y).ok_or_else(|| anyhow::anyhow!("cannot convert coordinates"));
            let (o, e, n) = (q(mid.0, mid.1)?, q(mid.0 + step, mid.1)?, q(mid.0, mid.1 + step)?);
            let rx = (e.0 - o.0).hypot(n.0 - o.0) / 100.0;
            let ry = (n.1 - o.1).hypot(e.1 - o.1) / 100.0;
            (((b[2] - b[0]) / rx).ceil() as usize, ((b[3] - b[1]) / ry).ceil() as usize)
        };
        ensure!(w > 0 && h > 0 && w.saturating_mul(h) < 40_000_000_000, "The exported map would be too large");
        let geo = GeoTransform { x0: b[0], y0: b[3], dx: (b[2] - b[0]) / w as f64, dy: (b[3] - b[1]) / h as f64 };
        let area = |x0: usize, y0: usize, w: usize, h: usize| {
            let (l, u) = geo.to_world(x0 as f64, y0 as f64);
            let (r, d) = geo.to_world((x0 + w) as f64, (y0 + h) as f64);
            [l, d, r, u]
        };
        let styled = format != "gtiff";
        if !styled {
            // Raw values.
            let u8s = t.sample == SampleType::U8;
            let bands = colour_bands(&t) + u8s as usize;
            let nd = t.nodata.unwrap_or(-9999.0);
            let wr = TiffWriter::create(
                dst, w, h, bands, if u8s { SampleType::U8 } else { SampleType::F32 }, u8s, (!u8s).then_some(nd), Some(geo), Some(&out), Compression::Deflate,
            )?;
            let (nx, ny) = wr.tiles();
            (0..nx * ny).into_par_iter().try_for_each(|i| -> Result<()> {
                let (tx, ty) = (i % nx, i / nx);
                // Unlike display tiles, partial ones still cover the full tile.
                let d = render(&self.cache, id, &t, &inv, area(tx * TILE, ty * TILE, TILE, TILE), TILE, TILE, !same)?;
                let n = colour_bands(&t);
                let inside = |p: usize| tx * TILE + p % TILE < w && ty * TILE + p / TILE < h;
                if u8s {
                    let mut o = vec![0u8; TILE * TILE * bands];
                    for (p, s) in d.iter().flat_map(|d| d.chunks_exact(t.bands)).enumerate() {
                        if !s[0].is_nan() && inside(p) {
                            for b in 0..n {
                                o[p * bands + b] = (s[b] + 0.5) as u8;
                            }
                            o[p * bands + n] = 255;
                        }
                    }
                    wr.put_tile(tx, ty, &o)
                } else {
                    let mut o = vec![nd as f32; TILE * TILE * bands];
                    for (p, s) in d.iter().flat_map(|d| d.chunks_exact(t.bands)).enumerate() {
                        if !s[0].is_nan() && inside(p) {
                            o[p * bands..(p + 1) * bands].copy_from_slice(&s[..n]);
                        }
                    }
                    wr.put_tile(tx, ty, bytes_of(&o))
                }
            })?;
            return wr.finish();
        }
        let pr = self.prepare(&t, st)?;
        if format == "gtiff-rgb" {
            let wr = TiffWriter::create(dst, w, h, 4, SampleType::U8, true, None, Some(geo), Some(&out), Compression::Deflate)?;
            let (nx, ny) = wr.tiles();
            (0..nx * ny).into_par_iter().try_for_each(|i| -> Result<()> {
                let (tx, ty) = (i % nx, i / nx);
                let d = self.draw(id, &t, &inv, area(tx * TILE, ty * TILE, TILE, TILE), TILE, TILE, geo.dx, &pr)?;
                wr.put_tile(tx, ty, &d.unwrap_or(vec![0; TILE * TILE * 4]))
            })?;
            return wr.finish();
        }
        // Plain images: limited by what viewers and the JPEG format accept.
        let cap = if format == "jpg" { 30_000.0 } else { 20_000.0 };
        let k = (cap / w.max(h) as f64).min(1.0);
        let (w, h) = (((w as f64 * k) as usize).max(1), ((h as f64 * k) as usize).max(1));
        let mut px = vec![0u8; w * h * 4];
        px.par_chunks_mut(w * 4 * 256).enumerate().try_for_each(|(i, rows)| -> Result<()> {
            let n = rows.len() / (w * 4);
            let y = |r: usize| b[3] - (b[3] - b[1]) * r as f64 / h as f64;
            // Strips of tiles keep the projection lattice accurate.
            for x0 in (0..w).step_by(256) {
                let cw = (w - x0).min(256);
                let x = |c: usize| b[0] + (b[2] - b[0]) * c as f64 / w as f64;
                if let Some(d) = self.draw(id, &t, &inv, [x(x0), y(i * 256 + n), x(x0 + cw), y(i * 256)], cw, n, geo.dx / k, &pr)? {
                    for r in 0..n {
                        rows[(r * w + x0) * 4..(r * w + x0 + cw) * 4].copy_from_slice(&d[r * cw * 4..(r + 1) * cw * 4]);
                    }
                }
            }
            Ok(())
        })?;
        std::fs::write(dst, if format == "jpg" { jpeg(&px, w, h, 90)? } else { png_bytes(&px, w, h)? })?;
        Ok(())
    }
}

fn bytes_of(v: &[f32]) -> &[u8] {
    // SAFETY: f32 has no padding and any byte pattern is a valid u8.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), v.len() * 4) }
}

fn pick(v: &[f32], q: f64) -> f32 {
    if v.is_empty() { 0.0 } else { v[((v.len() - 1) as f64 * q) as usize] }
}

pub fn wgs_bounds(t: &Tiff) -> Option<[f64; 4]> {
    Transformer::new(t.crs.as_ref()?, &Crs::wgs84()).bounds(t.bounds()?)
}

pub fn zooms(t: &Tiff) -> (u32, u32) {
    let Some(b) = wgs_bounds(t) else { return (0, 22) };
    let span = (b[2] - b[0]) / 360.0;
    let z = (t.width() as f64 / 256.0 / span.max(1e-12)).log2();
    let max = z.ceil().clamp(1.0, 26.0) as u32;
    (max.saturating_sub((t.width().max(t.height()) as f64 / 128.0).log2().ceil().max(0.0) as u32), max)
}

fn encode_auto(px: &[u8], w: usize, h: usize) -> Result<(Vec<u8>, &'static str)> {
    // JPEG is several times smaller, but cannot be transparent.
    if px.chunks_exact(4).all(|p| p[3] == 255) {
        return Ok((jpeg(px, w, h, 85)?, "image/jpeg"));
    }
    Ok((png_bytes(px, w, h)?, "image/png"))
}

fn jpeg(px: &[u8], w: usize, h: usize, q: u8) -> Result<Vec<u8>> {
    // Transparent areas become white.
    let rgb: Vec<u8> = px.chunks_exact(4).flat_map(|p| if p[3] == 0 { [255; 3] } else { [p[0], p[1], p[2]] }).collect();
    let mut o = Vec::with_capacity(w * h / 4);
    jpeg_encoder::Encoder::new(&mut o, q).encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)?;
    Ok(o)
}

fn png_bytes(px: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
    let mut o = Vec::with_capacity(px.len() / 3);
    let mut e = png::Encoder::new(&mut o, w as u32, h as u32);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Fast);
    e.write_header()?.write_image_data(px)?;
    Ok(o)
}
