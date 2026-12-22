//! Camera positions only, with timings.
use skyloom_engine::pipeline::*;
fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let t = std::time::Instant::now();
    let sink = |p: f32, m: &str| if !m.contains("keypoints") { eprintln!("{:6.1}s {p:5.1}% {m}", t.elapsed().as_secs_f32()) };
    let pr = Progress::new(&sink);
    let s = reconstruct(&list_images(a[1].as_ref())?, a.get(2).map(|p| p.as_ref()), &Options::default(), &pr)?;
    println!("{:?}", s.recon.lenses);
    for (p, q) in s.photos.iter().zip(&s.recon.poses) {
        if q.is_none() {
            println!("left out: {}", p.name);
        }
    }
    Ok(())
}
