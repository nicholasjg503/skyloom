//! Writing results. File names and JSON layouts follow OpenDroneMap's so that
//! existing tools can read them.
use crate::{dem::Grid, geometry::*, pipeline::Scene};
use anyhow::{Context, Result};
use rayon::prelude::*;
use serde_json::{json, Map, Value};
use skyloom_geo::{Crs, Tiff, Transformer};
use std::{
    fs::File,
    io::{BufWriter, Read, Write},
    path::Path,
};

pub type CloudPoint = ([f64; 3], [u8; 3]);

fn save(path: &Path, v: &Value) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(v)?).with_context(|| format!("cannot write {}", path.display()))
}

fn lens_json(l: &Lens) -> Value {
    let p = &l.p;
    json!({"projection_type": "brown", "width": l.width, "height": l.height, "focal_x": p[0], "focal_y": p[0],
        "c_x": p[1], "c_y": p[2], "k1": p[3], "k2": p[4], "p1": p[6], "p2": p[5], "k3": p[7]})
}

/// Camera models, poses and tie points.
pub fn cameras(sc: &Scene, dir: &Path) -> Result<()> {
    let id = |g: usize| {
        let i = sc.group.iter().position(|x| *x == g).unwrap_or(0);
        let m = &sc.photos[i].meta;
        format!("v2 {} {} {} {} brown {:.4}", m.make, m.model, m.width, m.height, m.focal_ratio.unwrap_or(0.85)).to_lowercase()
    };
    let cams: Map<String, Value> = sc.recon.lenses.iter().enumerate().map(|(g, l)| (id(g), lens_json(l))).collect();
    save(&dir.join("cameras.json"), &Value::Object(cams.clone()))?;

    let to_ll = sc.crs.as_ref().map(|c| Transformer::new(c, &Crs::wgs84()));
    let mut shots = Map::new();
    let mut feats = vec![];
    for (i, p) in sc.recon.poses.iter().enumerate() {
        let Some(p) = p else { continue };
        let ph = &sc.photos[i];
        let (w, t, c) = (log(&p.r), -(p.r * p.c), p.c + sc.offset);
        shots.insert(
            ph.name.clone(),
            json!({"rotation": w.as_slice(), "translation": t.as_slice(), "camera": id(sc.group[i]), "orientation": 1,
                "capture_time": ph.meta.time, "gps_position": [p.c.x, p.c.y, p.c.z]}),
        );
        let ll = to_ll.as_ref().and_then(|t| t.xy(c.x, c.y)).unwrap_or((c.x, c.y));
        feats.push(json!({"type": "Feature",
            "geometry": {"type": "Point", "coordinates": [ll.0, ll.1, c.z]},
            "properties": {"filename": ph.name, "camera": id(sc.group[i]), "focal": sc.lens(i).p[0],
                "width": ph.meta.width, "height": ph.meta.height, "capture_time": ph.meta.time,
                "translation": c.as_slice(), "rotation": w.as_slice()}}));
    }
    save(&dir.join("odm_report/shots.geojson"), &json!({"type": "FeatureCollection", "features": feats}))?;
    let pts: Map<String, Value> = sc
        .recon
        .points
        .iter()
        .step_by((sc.recon.points.len() / 40_000).max(1))
        .enumerate()
        .map(|(i, p)| (i.to_string(), json!({"coordinates": p.x.as_slice(), "color": [200, 200, 200]})))
        .collect();
    save(&dir.join("opensfm/reconstruction.json"), &json!([{"cameras": cams, "shots": shots, "points": pts}]))?;
    if let Some(c) = &sc.crs {
        let g = dir.join("odm_georeferencing");
        std::fs::create_dir_all(&g)?;
        std::fs::write(g.join("coords.txt"), format!("{}\n{} {}\n", coords_name(c), sc.offset.x, sc.offset.y))?;
        std::fs::write(g.join("proj.txt"), format!("{}\n", c.proj4))?;
        if sc.gcp_count > 0 {
            let f: Vec<Value> = sc
                .recon
                .gcp_err
                .iter()
                .map(|(n, e, u)| json!({"name": n, "error": e.as_slice(), "used": u}))
                .collect();
            save(&g.join("control_point_errors.json"), &json!(f))?;
        }
    }
    Ok(())
}

fn coords_name(c: &Crs) -> String {
    match c.epsg {
        Some(e) if (32601..=32660).contains(&e) => format!("WGS84 UTM {}N", e - 32600),
        Some(e) if (32701..=32760).contains(&e) => format!("WGS84 UTM {}S", e - 32700),
        _ => c.proj4.clone(),
    }
}

/// Compressed point cloud. `ground` marks points on the terrain model.
pub fn laz(path: &Path, pts: &[CloudPoint], offset: V3, crs: Option<&Crs>, ground: Option<&Grid>) -> Result<()> {
    use las::{point::Format, Builder, Color, Point, Transform, Vector, Vlr, Writer};
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut b = Builder::from((1, 2));
    b.point_format = Format::new(2)?;
    b.point_format.is_compressed = path.extension().is_some_and(|e| e == "laz");
    b.generating_software = "Skyloom".into();
    let t = |o: f64| Transform { scale: 0.001, offset: o };
    b.transforms = Vector { x: t(offset.x), y: t(offset.y), z: t(0.0) };
    if let Some(e) = crs.and_then(|c| c.epsg) {
        let keys: Vec<u16> = vec![1, 1, 0, 4, 1024, 0, 1, 1, 1025, 0, 1, 1, 3072, 0, 1, e as u16, 3076, 0, 1, 9001];
        b.vlrs.push(Vlr {
            user_id: "LASF_Projection".into(),
            record_id: 34735,
            description: "GeoTIFF keys".into(),
            data: keys.iter().flat_map(|k| k.to_le_bytes()).collect(),
        });
    }
    let mut w = Writer::from_path(path, b.into_header()?)?;
    for (p, c) in pts {
        let on_ground = ground.is_some_and(|g| (g.sample(p[0], p[1]) as f64 - p[2]).abs() < 0.2);
        w.write_point(Point {
            x: p[0] + offset.x,
            y: p[1] + offset.y,
            z: p[2],
            return_number: 1,
            number_of_returns: 1,
            classification: if on_ground { las::point::Classification::Ground } else { las::point::Classification::Unclassified },
            color: Some(Color { red: c[0] as u16 * 257, green: c[1] as u16 * 257, blue: c[2] as u16 * 257 }),
            ..Default::default()
        })?;
    }
    w.close()?;
    Ok(())
}

/// Order that makes any prefix an even sample of the whole.
pub fn shuffle<T>(v: &mut [T]) {
    let mut r = Rng(0x2545_f491_4f6c_dd1d);
    for i in (1..v.len()).rev() {
        v.swap(i, r.below(i + 1));
    }
}

/// Point cloud for the web viewer: a 64-byte header, then 16 bytes per point
/// (x, y, z as f32 relative to an origin, then r, g, b, class). The points are
/// shuffled, so a viewer can stop reading at any time and show what it has.
pub fn viewer_cloud(path: &Path, pts: &[(V3, [u8; 3], u8)]) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut lo = V3::repeat(f64::MAX);
    let mut hi = V3::repeat(f64::MIN);
    for p in pts {
        lo = lo.inf(&p.0);
        hi = hi.sup(&p.0);
    }
    if pts.is_empty() {
        (lo, hi) = (V3::zeros(), V3::zeros());
    }
    let mut w = BufWriter::with_capacity(1 << 20, File::create(path)?);
    let mut head = [0u8; 64];
    head[..4].copy_from_slice(b"SKPC");
    head[4..8].copy_from_slice(&1u32.to_le_bytes());
    head[8..16].copy_from_slice(&(pts.len() as u64).to_le_bytes());
    for a in 0..3 {
        head[16 + a * 8..24 + a * 8].copy_from_slice(&lo[a].to_le_bytes());
        head[40 + a * 4..44 + a * 4].copy_from_slice(&((hi[a] - lo[a]) as f32).to_le_bytes());
    }
    w.write_all(&head)?;
    for (p, c, k) in pts {
        let d = p - lo;
        let mut b = [0u8; 16];
        for a in 0..3 {
            b[a * 4..a * 4 + 4].copy_from_slice(&(d[a] as f32).to_le_bytes());
        }
        b[12..15].copy_from_slice(c);
        b[15] = *k;
        w.write_all(&b)?;
    }
    w.flush()?;
    Ok(())
}

/// Builds the viewer cloud from any LAS/LAZ file.
pub fn viewer_cloud_from_las(src: &Path, dst: &Path, max: usize) -> Result<()> {
    let mut r = las::Reader::from_path(src)?;
    let n = r.header().number_of_points() as usize;
    let every = n.div_ceil(max).max(1);
    let mut pts = Vec::with_capacity(n / every + 1);
    let mut wide = false;
    let mut i = 0usize;
    loop {
        let d = r.read_points(1_000_000)?;
        if d.is_empty() {
            break;
        }
        let mut rgb = d.rgb();
        for (((x, y), z), k) in d.x().zip(d.y()).zip(d.z()).zip(d.classification()) {
            let c = rgb.as_mut().and_then(|r| r.next()).map_or([180u16; 3], |c| [c.0, c.1, c.2]);
            if i % every == 0 {
                wide |= c.iter().any(|v| *v > 255);
                pts.push((V3::new(x, y, z), c, k));
            }
            i += 1;
        }
    }
    shuffle(&mut pts);
    let out: Vec<_> = pts.into_iter().map(|(p, c, k)| (p, c.map(|v| if wide { (v >> 8) as u8 } else { v as u8 }), k)).collect();
    viewer_cloud(dst, &out)
}

/// Textured surface as binary glTF. The grid is thinned where it is flat, by
/// splitting right triangles only while the height error exceeds `tol`.
pub fn mesh_glb(path: &Path, dsm: &Grid, ortho: &Path, tol: f32) -> Result<usize> {
    // Size to a power of two plus one, with 1..2k samples along the long side.
    let long = dsm.w.max(dsm.h);
    let n = (long.next_power_of_two() / 2).clamp(64, 1024) * if long > 1200 { 1 } else { 2 };
    let n = n.min(1024);
    let step = long as f64 / n as f64;
    let s = n + 1;
    let hz: Vec<f32> = (0..s * s)
        .into_par_iter()
        .map(|i| {
            let (x, y) = ((i % s) as f64 * step, (i / s) as f64 * step);
            if x > dsm.w as f64 || y > dsm.h as f64 {
                return f32::NAN;
            }
            let c = dsm.cell;
            dsm.sample(dsm.x0 + (x * c).clamp(c * 0.6, (dsm.w as f64 - 0.6) * c), dsm.y0 - (y * c).clamp(c * 0.6, (dsm.h as f64 - 0.6) * c))
        })
        .collect();
    // Error of leaving out each vertex, accumulated from fine to coarse.
    let mut err = vec![0f32; s * s];
    let idx = |x: usize, y: usize| y * s + x;
    let mut len = 1;
    while len < n {
        // Vertices at hypotenuse midpoints: first cell centres, then edges,
        // working on squares of side 2*len.
        let big = 2 * len;
        for y in (0..=n).step_by(len) {
            for x in (0..=n).step_by(len) {
                let (ox, oy) = ((x / len) % 2, (y / len) % 2);
                if ox + oy != 1 {
                    continue;
                }
                // Edge midpoint between two corners of the big square.
                let (a, b) = if ox == 1 { (idx(x - len, y), idx(x + len, y)) } else { (idx(x, y - len), idx(x, y + len)) };
                let mut e = gap(hz[idx(x, y)], hz[a], hz[b]);
                if len > 1 {
                    let q = len / 2;
                    // Children: centres of the four half squares touching this point.
                    for (dx, dy) in [(-1i64, -1i64), (1, -1), (-1, 1), (1, 1)] {
                        let (u, v) = (x as i64 + dx * q as i64, y as i64 + dy * q as i64);
                        if u >= 0 && v >= 0 && u <= n as i64 && v <= n as i64 {
                            e = e.max(err[idx(u as usize, v as usize)]);
                        }
                    }
                }
                err[idx(x, y)] = e;
            }
        }
        for y in (len..n).step_by(big) {
            for x in (len..n).step_by(big) {
                // Centre of the big square, on whichever diagonal splits it.
                let odd = ((x / big) + (y / big)) % 2 == 1;
                let (a, b) = if odd { (idx(x + len, y - len), idx(x - len, y + len)) } else { (idx(x - len, y - len), idx(x + len, y + len)) };
                let mut e = gap(hz[idx(x, y)], hz[a], hz[b]);
                for j in [idx(x - len, y), idx(x + len, y), idx(x, y - len), idx(x, y + len)] {
                    e = e.max(err[j]);
                }
                err[idx(x, y)] = e;
            }
        }
        len = big;
    }
    let mut vid = vec![u32::MAX; s * s];
    let mut pos: Vec<[f32; 3]> = vec![];
    let mut uv: Vec<[f32; 2]> = vec![];
    let mut tri: Vec<u32> = vec![];
    let (tex, tb) = texture(ortho, 4096)?;
    // Centre on the middle of the site; glTF is y-up, z towards the viewer.
    let mid = V3::new(dsm.x0 + dsm.w as f64 * dsm.cell / 2.0, dsm.y0 - dsm.h as f64 * dsm.cell / 2.0, 0.0);
    let base = hz.iter().copied().filter(|z| !z.is_nan()).fold(f32::MAX, f32::min);
    let mut stack = vec![((0, 0), (n, n), (n, 0)), ((n, n), (0, 0), (0, n))];
    while let Some((a, b, c)) = stack.pop() {
        let (a, b, c): ((usize, usize), (usize, usize), (usize, usize)) = (a, b, c);
        let m = ((a.0 + b.0) / 2, (a.1 + b.1) / 2);
        if a.0.abs_diff(c.0) + a.1.abs_diff(c.1) > 1 && err[idx(m.0, m.1)] > tol {
            stack.push((c, a, m));
            stack.push((b, c, m));
            continue;
        }
        let ids = [a, b, c].map(|p| idx(p.0, p.1));
        if ids.iter().any(|&i| hz[i].is_nan()) {
            continue;
        }
        for i in ids {
            if vid[i] == u32::MAX {
                vid[i] = pos.len() as u32;
                let (x, y) = (dsm.x0 + (i % s) as f64 * step * dsm.cell, dsm.y0 - (i / s) as f64 * step * dsm.cell);
                pos.push([(x - mid.x) as f32, hz[i] - base, -(y - mid.y) as f32]);
                uv.push([((x - tb[0]) / (tb[2] - tb[0])) as f32, ((tb[3] - y) / (tb[3] - tb[1])) as f32]);
            }
            tri.push(vid[i]);
        }
    }
    anyhow::ensure!(!tri.is_empty(), "the surface is empty");
    // Face up.
    for t in tri.chunks_exact_mut(3) {
        let [a, b, c] = [pos[t[0] as usize], pos[t[1] as usize], pos[t[2] as usize]];
        let up = (b[2] - a[2]) * (c[0] - a[0]) - (b[0] - a[0]) * (c[2] - a[2]);
        if up < 0.0 {
            t.swap(1, 2);
        }
    }
    write_glb(path, &pos, &uv, &tri, &tex)?;
    Ok(tri.len() / 3)
}

fn gap(m: f32, a: f32, b: f32) -> f32 {
    let e = (m - (a + b) * 0.5).abs();
    if e.is_nan() {
        // Follow the outline closely, but ignore areas that are entirely empty.
        if m.is_nan() && a.is_nan() && b.is_nan() { 0.0 } else { f32::MAX }
    } else {
        e
    }
}

/// The orthophoto as a JPEG no larger than `max`, with its local bounds.
fn texture(ortho: &Path, max: usize) -> Result<(Vec<u8>, [f64; 4])> {
    let t = Tiff::open(ortho)?;
    let lv = (0..t.levels.len()).find(|&i| t.levels[i].width.max(t.levels[i].height) <= max).unwrap_or(t.levels.len() - 1);
    let l = &t.levels[lv];
    let f = t.window(lv, 0, 0, l.width, l.height)?;
    let px: Vec<u8> = f.chunks_exact(t.bands).flat_map(|p| [p[0] as u8, p[1] as u8, p[2] as u8]).collect();
    let mut out = vec![];
    jpeg_encoder::Encoder::new(&mut out, 85).encode(&px, l.width as u16, l.height as u16, jpeg_encoder::ColorType::Rgb)?;
    Ok((out, t.bounds().context("orthophoto has no position")?))
}

fn write_glb(path: &Path, pos: &[[f32; 3]], uv: &[[f32; 2]], tri: &[u32], tex: &[u8]) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for p in pos {
        for a in 0..3 {
            lo[a] = lo[a].min(p[a]);
            hi[a] = hi[a].max(p[a]);
        }
    }
    let parts: [&[u8]; 4] = [bytemuck::cast_slice(pos), bytemuck::cast_slice(uv), bytemuck::cast_slice(tri), tex];
    let mut views = vec![];
    let mut bin: Vec<u8> = vec![];
    for (i, p) in parts.iter().enumerate() {
        let mut v = json!({"buffer": 0, "byteOffset": bin.len(), "byteLength": p.len()});
        if i < 3 {
            v["target"] = json!(if i == 2 { 34963 } else { 34962 });
        }
        views.push(v);
        bin.extend(*p);
        bin.resize(bin.len().next_multiple_of(4), 0);
    }
    let doc = json!({
        "asset": {"version": "2.0", "generator": "Skyloom"},
        "extensionsUsed": ["KHR_materials_unlit"],
        "scene": 0, "scenes": [{"nodes": [0]}], "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0, "TEXCOORD_0": 1}, "indices": 2, "material": 0}]}],
        "materials": [{"pbrMetallicRoughness": {"baseColorTexture": {"index": 0}, "metallicFactor": 0.0, "roughnessFactor": 1.0},
            "extensions": {"KHR_materials_unlit": {}}, "doubleSided": true}],
        "textures": [{"source": 0, "sampler": 0}], "samplers": [{"magFilter": 9729, "minFilter": 9987, "wrapS": 33071, "wrapT": 33071}],
        "images": [{"bufferView": 3, "mimeType": "image/jpeg"}],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": pos.len(), "type": "VEC3", "min": lo, "max": hi},
            {"bufferView": 1, "componentType": 5126, "count": uv.len(), "type": "VEC2"},
            {"bufferView": 2, "componentType": 5125, "count": tri.len(), "type": "SCALAR"}],
        "bufferViews": views, "buffers": [{"byteLength": bin.len()}]
    });
    let mut js = serde_json::to_vec(&doc)?;
    js.resize(js.len().next_multiple_of(4), b' ');
    let mut w = BufWriter::new(File::create(path)?);
    w.write_all(b"glTF")?;
    w.write_all(&2u32.to_le_bytes())?;
    w.write_all(&((12 + 8 + js.len() + 8 + bin.len()) as u32).to_le_bytes())?;
    w.write_all(&(js.len() as u32).to_le_bytes())?;
    w.write_all(b"JSON")?;
    w.write_all(&js)?;
    w.write_all(&(bin.len() as u32).to_le_bytes())?;
    w.write_all(b"BIN\0")?;
    w.write_all(&bin)?;
    w.flush()?;
    Ok(())
}

pub struct Totals {
    pub seconds: f64,
    pub gsd: f64,
    pub area: f64,
    pub cloud_points: usize,
}

pub fn stats(sc: &Scene, dir: &Path, t: &Totals) -> Result<()> {
    let placed = sc.recon.poses.iter().flatten().count();
    let times: Vec<f64> = sc.photos.iter().map(|p| p.meta.time).filter(|t| *t > 0.0).collect();
    let span = |f: fn(f64, f64) -> f64| times.iter().copied().reduce(f).unwrap_or(0.0);
    let day = |t: f64| {
        let z = (t / 86400.0).floor() as i64 + 719468;
        let era = z.div_euclid(146097);
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
        let s = t.rem_euclid(86400.0) as i64;
        format!("{:02}/{:02}/{} at {:02}:{:02}:{:02}", d, m, yoe + era * 400 + (m <= 2) as i64, s / 3600, s / 60 % 60, s % 60)
    };
    let mean3 = |e: &V3| json!({"x": e.x, "y": e.y, "z": e.z});
    let mut v = json!({
        "engine": "Skyloom",
        "engine_version": env!("CARGO_PKG_VERSION"),
        "processing_statistics": {"area": t.area, "start_date": day(span(f64::min)), "end_date": day(span(f64::max))},
        "reconstruction_statistics": {
            "initial_shots_count": sc.photos.len(), "reconstructed_shots_count": placed,
            "reconstructed_points_count": sc.recon.points.len(), "reprojection_error_pixels": sc.recon.rms_px,
            "observations_count": sc.recon.points.iter().map(|p| p.obs.len()).sum::<usize>(),
            "has_gps": sc.recon.gps_rms.is_some(), "has_gcp": sc.gcp_count > 0},
        "odm_processing_statistics": {"total_time": t.seconds, "average_gsd": t.gsd * 100.0},
        "point_cloud_statistics": {"dense": t.cloud_points > 0,
            "stats": {"statistic": [{"name": "X", "count": t.cloud_points}]}},
        "camera_errors": sc.recon.lenses.iter().map(lens_json).collect::<Vec<_>>(),
    });
    if let Some(e) = sc.recon.gps_rms {
        v["gps_errors"] = json!({"rms": mean3(&V3::from(e)), "average_error": V3::from(e).norm()});
    }
    let used: Vec<V3> = sc.recon.gcp_err.iter().filter(|e| e.2).map(|e| e.1).collect();
    if !used.is_empty() {
        let n = used.len() as f64;
        let r = V3::from_fn(|a, _| (used.iter().map(|e| e[a].powi(2)).sum::<f64>() / n).sqrt());
        v["gcp_errors"] = json!({"rms": mean3(&r), "average_error": used.iter().map(|e| e.norm()).sum::<f64>() / n,
            "points": sc.recon.gcp_err.iter().map(|(n, e, u)| json!({"name": n, "error": e.as_slice(), "used": u})).collect::<Vec<_>>()});
    }
    save(&dir.join("odm_report/stats.json"), &v)
}

pub fn read_json(p: &Path) -> Result<Value> {
    let mut s = String::new();
    File::open(p)?.read_to_string(&mut s)?;
    Ok(serde_json::from_str(&s)?)
}
