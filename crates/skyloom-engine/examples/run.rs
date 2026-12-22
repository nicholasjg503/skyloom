use skyloom_engine::pipeline::*;
fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let sink = |p: f32, m: &str| if !m.contains("keypoints") { eprintln!("{p:5.1}% {m}") };
    let o = Options { dtm: true, ..Default::default() };
    run(&list_images(a[1].as_ref())?, a.get(3).map(|p| p.as_ref()), a[2].as_ref(), &o, &sink)
}
