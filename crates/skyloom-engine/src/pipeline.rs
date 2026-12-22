//! The whole job, from a folder of photos to map products.
use crate::{
    features::{self, Features},
    geometry::*,
    image::{self, Meta, Rgb},
    matching::{self, View},
    dem, dense, ortho, output, sfm,
};
use anyhow::{ensure, Context, Result};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use skyloom_geo::{Crs, Transformer};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Instant,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Long side used for finding tie points.
    pub feature_size: usize,
    pub max_features: usize,
    /// Neighbours matched per photo.
    pub neighbors: usize,
    /// Long side used for dense matching.
    pub dense_size: usize,
    /// Pixel sizes in metres; never finer than the photos support.
    pub ortho_res: f64,
    pub dem_res: f64,
    pub ortho: bool,
    pub dsm: bool,
    pub dtm: bool,
    pub cloud: bool,
    pub mesh: bool,
    /// Ignore GPS accuracy stated in the photos and use this many metres.
    pub gps_accuracy: Option<f64>,
    pub fix_lens: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            feature_size: 2000,
            max_features: 6000,
            neighbors: 14,
            dense_size: 1224,
            ortho_res: 0.05,
            dem_res: 0.05,
            ortho: true,
            dsm: true,
            dtm: false,
            cloud: true,
            mesh: true,
            gps_accuracy: None,
            fix_lens: false,
        }
    }
}

pub struct Progress<'a> {
    pub start: Instant,
    pub sink: &'a (dyn Fn(f32, &str) + Sync),
    at: Mutex<f32>,
}

impl<'a> Progress<'a> {
    pub fn new(sink: &'a (dyn Fn(f32, &str) + Sync)) -> Self {
        Self { start: Instant::now(), sink, at: Mutex::new(0.0) }
    }
    /// Reports overall progress in percent with a message.
    pub fn at(&self, pct: f32, msg: impl AsRef<str>) {
        *self.at.lock().unwrap() = pct;
        self.log(msg);
    }
    pub fn log(&self, msg: impl AsRef<str>) {
        let p = *self.at.lock().unwrap();
        (self.sink)(p, &format!("[{:>6.1}s] {}", self.start.elapsed().as_secs_f32(), msg.as_ref()));
    }
}

/// Photos that have been read and reduced once.
pub struct Photo {
    pub path: PathBuf,
    pub name: String,
    pub meta: Meta,
    /// Reduced colour image for dense matching.
    pub small: Rgb,
}

pub struct Scene {
    pub photos: Vec<Photo>,
    pub crs: Option<Crs>,
    /// Added to local coordinates to get CRS coordinates.
    pub offset: V3,
    pub group: Vec<usize>,
    pub recon: sfm::Recon,
    pub gcp_count: usize,
}

impl Scene {
    pub fn lens(&self, i: usize) -> &Lens {
        &self.recon.lenses[self.group[i]]
    }
}

pub fn list_images(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("cannot open {}", dir.display()))?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.is_file() && image::is_image(p))
        .collect();
    v.sort();
    Ok(v)
}

/// Camera positions, lens and sparse points.
pub fn reconstruct(images: &[PathBuf], gcp: Option<&Path>, opt: &Options, pr: &Progress) -> Result<Scene> {
    ensure!(images.len() >= 3, "At least 3 photos are needed, found {}", images.len());
    // A damaged photo should not stop the rest.
    let skip = |p: &Path| pr.log(format!("skipped {}: it is not a photo that can be read", p.file_name().unwrap_or_default().to_string_lossy()));
    let read: Vec<Option<Meta>> = images.par_iter().map(|p| image::read_meta(p).ok()).collect();
    images.iter().zip(&read).filter(|x| x.1.is_none()).for_each(|x| skip(x.0));
    let (images, metas): (Vec<&PathBuf>, Vec<Meta>) = images.iter().zip(read).filter_map(|(p, m)| Some((p, m?))).unzip();
    ensure!(images.len() >= 3, "Fewer than 3 of the photos could be read. Use JPEG or TIFF files.");
    let located = metas.iter().filter(|m| m.lat.is_some()).count();
    pr.log(format!("{} photos, {located} with GPS", images.len()));

    let gcp_text = gcp.map(std::fs::read_to_string).transpose().context("cannot read the control point file")?;
    let gcp_file = gcp_text.as_deref().map(parse_gcps).transpose()?;
    // Work in the control points' CRS when it is metric, else in the local UTM zone.
    let crs = match &gcp_file {
        Some((c, _)) if !c.is_geographic() => Some(c.clone()),
        _ if located * 2 > images.len() => {
            let k = metas.iter().find(|m| m.lat.is_some()).unwrap();
            Some(Crs::utm_for(k.lon.unwrap(), k.lat.unwrap())?)
        }
        Some((_, v)) if !v.is_empty() => Some(Crs::utm_for(v[0].1.x, v[0].1.y)?),
        _ => None,
    };
    let mut pos: Vec<Option<V3>> = vec![None; metas.len()];
    if let Some(c) = &crs {
        let t = Transformer::new(&Crs::wgs84(), c);
        for (p, m) in pos.iter_mut().zip(&metas) {
            if let (Some(la), Some(lo)) = (m.lat, m.lon) {
                *p = t.xy(lo, la).map(|(e, n)| V3::new(e, n, m.alt.unwrap_or(0.0)));
            }
        }
    }
    let mut gcps: Vec<(String, V3, String, V2)> = vec![];
    if let (Some((gc, v)), Some(c)) = (gcp_file, &crs) {
        let t = Transformer::new(&gc, c);
        for (name, p, img, px) in v {
            if let Some((e, n)) = t.xy(p.x, p.y) {
                gcps.push((name, V3::new(e, n, p.z), img, px));
            }
        }
    }
    let known: Vec<V3> = pos.iter().flatten().copied().chain(gcps.iter().map(|g| g.1)).collect();
    let offset = if known.is_empty() {
        V3::zeros()
    } else {
        let m = known.iter().sum::<V3>() / known.len() as f64;
        V3::new(m.x.round(), m.y.round(), 0.0)
    };
    for p in pos.iter_mut().flatten() {
        *p -= offset;
    }

    // One lens per camera body, focal length and image size.
    let mut keys: Vec<String> = vec![];
    let (mut lenses, mut unknown, mut group) = (vec![], vec![], vec![]);
    for m in &metas {
        let k = format!("{}|{}|{}|{}|{:.3}", m.make, m.model, m.width, m.height, m.focal_mm);
        let g = keys.iter().position(|q| *q == k).unwrap_or_else(|| {
            keys.push(k);
            unknown.push(m.focal_ratio.is_none());
            lenses.push(Lens { width: m.width, height: m.height, p: [m.focal_ratio.unwrap_or(0.85), 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] });
            keys.len() - 1
        });
        group.push(g);
    }

    let done = AtomicUsize::new(0);
    let mut feats_photos: Vec<Option<(Features, Photo)>> = images
        .par_iter()
        .zip(metas)
        .map(|(p, mut meta)| {
            let Ok(full) = image::decode(p) else {
                skip(p);
                return None;
            };
            (meta.width, meta.height) = (full.w, full.h);
            let f = full.fit(opt.feature_size);
            let ratio = full.w as f32 / f.w as f32;
            let small = if opt.dense_size <= opt.feature_size { f.fit(opt.dense_size) } else { full.fit(opt.dense_size) };
            drop(full);
            let ft = features::extract(&f.gray(), opt.max_features, ratio);
            let k = done.fetch_add(1, Ordering::Relaxed) + 1;
            let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            pr.at(2.0 + 18.0 * k as f32 / images.len() as f32, format!("{name}: {} keypoints ({k}/{})", ft.kps.len(), images.len()));
            Some((ft, Photo { path: p.to_path_buf(), name, meta, small }))
        })
        .collect();
    let ok: Vec<bool> = feats_photos.iter().map(|f| f.is_some()).collect();
    let mut k = ok.iter();
    pos.retain(|_| *k.next().unwrap());
    let mut k = ok.iter();
    group.retain(|_| *k.next().unwrap());
    let (feats, photos): (Vec<Features>, Vec<Photo>) = feats_photos.drain(..).flatten().unzip();
    ensure!(photos.len() >= 3, "Fewer than 3 of the photos could be read. Use JPEG or TIFF files.");

    let cand = matching::candidates(&pos, &feats, opt.neighbors);
    pr.at(20.0, format!("matching {} photo pairs", cand.len()));
    let mut views: Vec<View> = feats.iter().zip(&group).map(|(f, &g)| View::new(f, lenses[g])).collect();
    let seeds: Vec<Vec<(u32, u32)>> =
        cand.par_iter().map(|c| matching::coherent(&feats[c.0], &feats[c.1], &matching::coarse(&feats[c.0].desc, &feats[c.1].desc, 900, 0.85))).collect();
    if !opt.fix_lens {
        for g in 0..lenses.len() {
            let own: Vec<_> = cand.iter().zip(&seeds).filter(|(c, _)| group[c.0] == g && group[c.1] == g).map(|(c, s)| ((c.0, c.1), s.as_slice())).collect();
            let k1 = matching::calibrate_radial(&views, &own, lenses[g]);
            if k1 != 0.0 {
                pr.log(format!("lens {}: starting radial distortion {k1:.2}", g + 1));
                lenses[g].p[3] = k1;
            }
        }
        views.par_iter_mut().zip(&group).for_each(|(v, &g)| v.relens(lenses[g]));
    }
    let pairs = matching::match_all(&views, &cand, &seeds);
    let total: usize = pairs.iter().map(|p| p.m.len()).sum();
    pr.at(28.0, format!("{} pairs overlap, {total} matches", pairs.len()));
    ensure!(!pairs.is_empty(), "None of the photos seem to overlap.");

    let gps = pos
        .iter()
        .zip(&photos)
        .map(|(p, q)| {
            let xy = opt.gps_accuracy.or(q.meta.acc_xy).unwrap_or(2.0).clamp(0.02, 20.0);
            let z = opt.gps_accuracy.map(|a| a * 1.5).or(q.meta.acc_z).unwrap_or(3.0).clamp(0.03, 30.0);
            p.map(|p| (p, V3::new(xy, xy, z)))
        })
        .collect();
    let by_name: FxHashMap<String, usize> = photos.iter().enumerate().map(|(i, p)| (p.name.to_ascii_lowercase(), i)).collect();
    let mut marks: Vec<sfm::Gcp> = vec![];
    for (name, p, img, px) in gcps {
        let Some(&i) = by_name.get(&img.to_ascii_lowercase()) else { continue };
        let q = p - offset;
        let uv = lenses[group[i]].to_norm(px.x, px.y);
        match marks.iter_mut().find(|g| (g.pos - q).norm() < 1e-4) {
            Some(g) => g.obs.push((i, uv)),
            None => marks.push(sfm::Gcp { name: if name.is_empty() { format!("gcp{}", marks.len() + 1) } else { name }, pos: q, obs: vec![(i, uv)] }),
        }
    }
    if !marks.is_empty() {
        pr.log(format!("{} ground control points marked in these photos", marks.len()));
    }
    let gcp_count = marks.len();
    let norm: Vec<&[V2]> = views.iter().map(|v| v.n.as_slice()).collect();
    let inp = sfm::Input { lenses, focal_unknown: unknown, group: group.clone(), gps, kps: norm, pairs, gcps: marks, fix_lens: opt.fix_lens };
    let recon = sfm::run(&inp, &|m| pr.log(m))?;
    let placed = recon.poses.iter().flatten().count();
    pr.at(35.0, format!("placed {placed} of {} photos, {} points, {:.2} px error", photos.len(), recon.points.len(), recon.rms_px));
    if recon.gps_rms.is_none() && !recon.gcp_err.iter().any(|g| g.2) {
        pr.log("warning: there are no usable GPS positions or control points, so the map has no true position, size or direction, and measurements on it are not in real units");
    }
    if let Some(e) = recon.gps_rms {
        pr.log(format!("difference to GPS: {:.2} m east, {:.2} m north, {:.2} m up", e[0], e[1], e[2]));
    }
    for (n, e, used) in &recon.gcp_err {
        pr.log(format!("{n}: {:+.3} m east, {:+.3} m north, {:+.3} m up{}", e.x, e.y, e.z, if *used { "" } else { " (not used)" }));
    }
    drop(inp);
    drop(views);
    Ok(Scene { photos, crs, offset, group, recon, gcp_count })
}

type GcpRow = (String, V3, String, V2);

/// ODM's `gcp_list.txt`: a CRS line, then `x y z px py photo [name]`.
pub fn parse_gcps(text: &str) -> Result<(Crs, Vec<GcpRow>)> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    let crs = Crs::parse(lines.next().context("the control point file is empty")?)?;
    let mut out = vec![];
    for l in lines {
        let f: Vec<&str> = l.split_whitespace().collect();
        ensure!(f.len() >= 6, "bad control point line: '{l}'");
        let num = |i: usize| f[i].parse::<f64>().with_context(|| format!("bad control point line: '{l}'"));
        out.push((f.get(6).unwrap_or(&"").to_string(), V3::new(num(0)?, num(1)?, num(2)?), f[5].to_string(), V2::new(num(3)?, num(4)?)));
    }
    Ok((crs, out))
}

/// Runs everything and writes results below `out`.
pub fn run(images: &[PathBuf], gcp: Option<&Path>, out: &Path, opt: &Options, sink: &(dyn Fn(f32, &str) + Sync)) -> Result<()> {
    let pr = Progress::new(sink);
    std::fs::create_dir_all(out)?;
    let sc = reconstruct(images, gcp, opt, &pr)?;
    output::cameras(&sc, out)?;

    // Ground sampling distance: height over focal length, typical photo.
    let mut g: Vec<f64> = sc
        .recon
        .points
        .iter()
        .step_by(7)
        .flat_map(|p| p.obs.iter().filter_map(|o| {
            let l = sc.lens(o.0 as usize);
            Some(sc.recon.poses[o.0 as usize]?.cam(&p.x).z / (l.p[0] * l.long()))
        }))
        .collect();
    g.sort_by(f64::total_cmp);
    let gsd = g[g.len() / 2];
    let ratio = sc.photos.iter().map(|p| p.meta.width as f64 / p.small.w as f64).sum::<f64>() / sc.photos.len() as f64;
    let dense_gsd = gsd * ratio;
    pr.log(format!("ground sampling distance {:.1} cm per pixel", gsd * 100.0));
    if !(opt.ortho || opt.dsm || opt.dtm || opt.cloud || opt.mesh) {
        return Ok(());
    }

    let (mut lo, mut hi) = (V3::repeat(f64::MAX), V3::repeat(f64::MIN));
    let mut axis: Vec<Vec<f64>> = (0..3).map(|a| sc.recon.points.iter().map(|p| p.x[a]).collect()).collect();
    for a in 0..3 {
        axis[a].sort_by(f64::total_cmp);
        let n = axis[a].len();
        let (l, h) = (axis[a][n / 500], axis[a][n - 1 - n / 500]);
        let pad = if a == 2 { 0.5 * (h - l) + 10.0 } else { 0.15 * (h - l) + 40.0 * dense_gsd };
        (lo[a], hi[a]) = (l - pad, h + pad);
    }
    // Keep the grid within a sane size for the machine.
    let mut cell = dense_gsd;
    let budget = (ortho::memory_total() as f64 * 0.25 / 40.0).max(4e6);
    let cells = (hi.x - lo.x) * (hi.y - lo.y) / (cell * cell);
    if cells > budget {
        cell *= (cells / budget).sqrt();
        pr.log(format!("large site: surface grid coarsened to {:.1} cm to fit in memory", cell * 100.0));
    }
    let voxel = opt.cloud.then_some(cell * 1.6);
    let fusion = dem::Fusion::new(dem::Grid::new([lo.x, lo.y, hi.x, hi.y], cell), lo.z, hi.z, voxel);
    let pairs = dense::choose_pairs(&sc, 3);
    pr.at(36.0, format!("dense matching {} pairs at {} px", pairs.len(), opt.dense_size));
    let (done, found) = (AtomicUsize::new(0), AtomicUsize::new(0));
    dense::par_pairs(&pairs, |id, a, b| {
        let mut p = fusion.patch(id);
        let n = dense::match_pair(&sc, a, b, |x, c| p.add(x, c));
        p.commit();
        found.fetch_add(n, Ordering::Relaxed);
        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
        if d % (pairs.len() / 20).max(1) == 0 {
            pr.at(36.0 + 34.0 * d as f32 / pairs.len() as f32, format!("matched {d}/{} pairs", pairs.len()));
        }
    });
    ensure!(found.load(Ordering::Relaxed) > 1000, "No surface could be matched. The photos may be blurred or show mostly water or uniform ground.");
    let (mut dsm, mut lowest) = fusion.finish();
    let cloud = fusion.cloud(&dsm);
    drop(fusion);
    dem::median(&mut dsm, 1);
    dem::fill_inside(&mut dsm, (dense_gsd * 25.0).clamp(1.0, 8.0));
    dsm.trim(&mut lowest);
    let area = dsm.z.par_iter().filter(|z| !z.is_nan()).count() as f64 * dsm.cell * dsm.cell;
    pr.at(74.0, format!("surface model {}x{} at {:.1} cm, {:.2} ha, {} cloud points", dsm.w, dsm.h, dsm.cell * 100.0, area / 1e4, cloud.len()));

    let dtm = opt.dtm.then(|| dem::terrain(&dsm, &lowest, 18.0, 60.0, 0.15));
    let geo = |g: &dem::Grid| skyloom_geo::GeoTransform { x0: g.x0 + sc.offset.x, y0: g.y0 + sc.offset.y, dx: g.cell, dy: g.cell };
    let dem_res = opt.dem_res.max(dsm.cell);
    let save_dem = |g: &dem::Grid, name: &str| -> Result<()> {
        let r = if dem_res > g.cell * 1.02 { &g.resample(dem_res) } else { g };
        let z: Vec<f32> = r.z.par_iter().map(|v| if v.is_nan() { -9999.0 } else { *v }).collect();
        skyloom_geo::tiff::write_f32(out.join("odm_dem").join(name), &z, r.w, r.h, -9999.0, geo(r), sc.crs.as_ref())
    };
    if opt.dsm {
        save_dem(&dsm, "dsm.tif")?;
    }
    if let Some(d) = &dtm {
        save_dem(d, "dtm.tif")?;
        pr.at(77.0, "terrain model done");
    }

    let points = cloud.len();
    let ortho_path = out.join("odm_orthophoto/odm_orthophoto.tif");
    let clouds = || -> Result<()> {
        if !opt.cloud {
            return Ok(());
        }
        output::laz(&out.join("odm_georeferencing/odm_georeferenced_model.laz"), &cloud, sc.offset, sc.crs.as_ref(), dtm.as_ref())?;
        let mut v: Vec<(V3, [u8; 3], u8)> = cloud.iter().map(|(p, c)| (V3::from(*p) + sc.offset, *c, 1)).collect();
        output::shuffle(&mut v);
        output::viewer_cloud(&out.join("viewer/cloud.bin"), &v)
    };
    let imagery = || -> Result<()> {
        if opt.ortho || opt.mesh {
            let res = opt.ortho_res.max(gsd);
            let (w, h) = ortho::render(&sc, &dsm, res, &ortho_path, &pr, (78.0, 96.0))?;
            pr.log(format!("orthophoto {w}x{h} at {:.1} cm", res * 100.0));
        }
        Ok(())
    };
    let (a, b) = rayon::join(imagery, clouds);
    a?;
    b?;
    if opt.mesh {
        // Local bounds are needed for texture coordinates.
        let mut g = dsm.clone();
        g.x0 += sc.offset.x;
        g.y0 += sc.offset.y;
        let n = output::mesh_glb(&out.join("odm_texturing/odm_textured_model_geo.glb"), &g, &ortho_path, (dsm.cell * 0.7) as f32)?;
        pr.at(98.0, format!("textured model with {n} triangles"));
    }
    let secs = pr.start.elapsed().as_secs_f64();
    output::stats(&sc, out, &output::Totals { seconds: secs, gsd, area, cloud_points: points })?;
    pr.at(100.0, format!("done in {:.0} s", secs));
    Ok(())
}
