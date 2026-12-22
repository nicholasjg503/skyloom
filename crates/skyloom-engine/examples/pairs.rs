//! Shows how well pairs of consecutive photos match at each step.
use rayon::prelude::*;
use skyloom_engine::{features, geometry::*, image, matching::*};
fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let size: usize = a.get(2).map_or(2000, |s| s.parse().unwrap());
    let max: usize = a.get(3).map_or(6000, |s| s.parse().unwrap());
    let l = skyloom_engine::pipeline::list_images(a[1].as_ref())?;
    let t = std::time::Instant::now();
    let f: Vec<_> = l
        .par_iter()
        .map(|p| {
            let im = image::decode(p).unwrap();
            let s = im.fit(size);
            (features::extract(&s.gray(), max, im.w as f32 / s.w as f32), im.w, im.h)
        })
        .collect();
    eprintln!("features {:?}", t.elapsed());
    let lens = Lens { width: f[0].1, height: f[0].2, p: [0.7378, 0.0144, -0.0068, 0.0066, -0.0291, 0.0063, -0.0027, 0.0226] };
    let t = std::time::Instant::now();
    for i in 0..l.len() - 1 {
        for j in [i + 1, i + 2] {
            if j >= l.len() {
                continue;
            }
            let (va, vb) = (View::new(&f[i].0, lens), View::new(&f[j].0, lens));
            let q = coherent(va.f, vb.f, &coarse(&va.f.desc, &vb.f.desc, 900, 0.85));
            let d = coherent(va.f, vb.f, &coarse(&va.f.desc, &vb.f.desc, 3500, 0.88));
            let r = expand(&va, &vb, &q, 1);
            let m = expand(&va, &vb, &d, 1);
            let n = |r: &Option<(Relative, Vec<(u32, u32)>)>| r.as_ref().map_or((0, 0.0), |r| (r.1.len(), log(&r.0.r).norm().to_degrees()));
            println!("{} +{}: seeds {} deep {} quick {:?} result {:?}", l[i].file_name().unwrap().to_string_lossy(), j - i, q.len(), d.len(), n(&r), n(&m));
        }
    }
    println!("{:?}", t.elapsed());
    Ok(())
}
