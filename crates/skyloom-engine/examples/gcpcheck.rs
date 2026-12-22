//! Checks control point handling: moves a map by a known amount using made-up
//! control points, and measures how closely it follows.
use skyloom_engine::{geometry::V3, pipeline::*};
fn main() -> anyhow::Result<()> {
    let dir = std::env::args().nth(1).unwrap();
    let l = list_images(dir.as_ref())?;
    let sink = |_: f32, m: &str| if m.contains("control") || m.contains("gcp") { println!("{m}") };
    let pr = Progress::new(&sink);
    let o = Options::default();
    let a = reconstruct(&l, None, &o, &pr)?;
    // Turned by 3 degrees, 1% larger, and shifted.
    let (sn, cs) = 3f64.to_radians().sin_cos();
    let there = |p: &V3| V3::new(1.01 * (cs * p.x - sn * p.y) + 12.0, 1.01 * (sn * p.x + cs * p.y) - 7.0, 1.01 * p.z + 25.0);
    let mut pts: Vec<_> = a.recon.points.iter().filter(|p| p.obs.len() >= 4).collect();
    pts.sort_by(|p, q| p.x.x.total_cmp(&q.x.x));
    let used: Vec<_> = (0..8).map(|i| (i, pts[i * (pts.len() - 1) / 7])).collect();
    let mut t = String::from("EPSG:32617\n");
    for (i, p) in &used {
        let q = there(&p.x) + a.offset;
        for ob in &p.obs {
            let k = ob.0 as usize;
            let lens = a.lens(k);
            let n = a.recon.poses[k].unwrap().project(lens, &p.x).unwrap();
            let long = lens.width.max(lens.height) as f64;
            let (x, y) = (n.x * long + lens.width as f64 / 2.0, n.y * long + lens.height as f64 / 2.0);
            t += &format!("{} {} {} {x} {y} {} P{i}\n", q.x, q.y, q.z, a.photos[k].name);
        }
    }
    let f = std::env::temp_dir().join("skyloom_gcp_check.txt");
    std::fs::write(&f, t)?;
    let b = reconstruct(&l, Some(&f), &o, &pr)?;
    std::fs::remove_file(&f)?;
    let off = |s: &Scene, k: usize| s.recon.poses[k].unwrap().c + s.offset;
    for k in 0..a.photos.len() {
        if let (Some(p), Some(_)) = (a.recon.poses[k], b.recon.poses[k]) {
            let e = off(&b, k) - (there(&p.c) + a.offset);
            println!("{} camera off by {:.3} {:.3} {:.3} m", a.photos[k].name, e.x, e.y, e.z);
        }
    }
    Ok(())
}
