mod auth;
mod db;
mod engine_opts;
mod formula;
mod jobs;
mod measure;
mod tiles;
mod ui;
mod web;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::{io::Write, net::SocketAddr, path::PathBuf, sync::Arc};
use tower::Layer;

#[derive(Parser)]
#[command(version, about = "Turn drone photos into maps, elevation models and 3D models.")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the web server
    Serve {
        /// Where to keep the database, photos and maps
        #[arg(long, env = "SKYLOOM_DATA", default_value = "data")]
        data: PathBuf,
        /// Address to listen on; use 0.0.0.0:8000 to allow other computers
        #[arg(long, env = "SKYLOOM_LISTEN", default_value = "127.0.0.1:8000")]
        listen: SocketAddr,
        /// Maps to process at the same time
        #[arg(long, default_value_t = 1)]
        jobs: usize,
        /// Memory for map tiles, in MB
        #[arg(long, default_value_t = 512)]
        cache: usize,
    },
    /// Make maps from a folder of photos without the web server
    Process {
        photos: PathBuf,
        /// Folder for the results
        #[arg(short, long)]
        output: PathBuf,
        /// Ground control points (gcp_list.txt)
        #[arg(long)]
        gcp: Option<PathBuf>,
        /// fast, balanced or high
        #[arg(short, long, default_value = "balanced")]
        quality: String,
        /// Orthophoto pixel size in cm
        #[arg(long, default_value_t = 5.0)]
        ortho_resolution: f64,
        /// Elevation model pixel size in cm
        #[arg(long, default_value_t = 5.0)]
        dem_resolution: f64,
        /// Trust in photo positions, in metres
        #[arg(long)]
        gps_accuracy: Option<f64>,
        #[arg(long, hide = true)]
        settings: Option<String>,
        #[arg(long, hide = true)]
        machine: bool,
    },
    /// Set a user's password; creates an administrator if the user is new.
    /// The password is read from standard input.
    Password {
        username: String,
        #[arg(long, env = "SKYLOOM_DATA", default_value = "data")]
        data: PathBuf,
    },
}

fn check_cpu() -> Result<()> {
    // `is_x86_feature_detected!` is always true for features the build assumes,
    // so ask the processor directly.
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        use std::arch::x86_64::{__cpuid, __cpuid_count};
        let (max, one) = (__cpuid(0).eax, __cpuid(1));
        if max < 7 || one.ecx >> 12 & 1 == 0 || __cpuid_count(7, 0).ebx >> 5 & 1 == 0 {
            bail!("This build needs a processor with AVX2 (2013 or newer). See the README for building for older ones.");
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    check_cpu()?;
    match Cli::parse().cmd {
        Cmd::Serve { data, listen, jobs, cache } => {
            tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(serve(data, listen, jobs.max(1), cache))
        }
        Cmd::Process { photos, output, gcp, quality, ortho_resolution, dem_resolution, gps_accuracy, settings, machine } => {
            let opt = match settings {
                Some(s) => serde_json::from_str(&s)?,
                None => {
                    if !["fast", "balanced", "high"].contains(&quality.as_str()) {
                        bail!("quality must be fast, balanced or high");
                    }
                    let mut l = vec![
                        serde_json::json!({"name": "quality", "value": quality}),
                        serde_json::json!({"name": "orthophoto-resolution", "value": ortho_resolution}),
                        serde_json::json!({"name": "dem-resolution", "value": dem_resolution}),
                    ];
                    if let Some(g) = gps_accuracy {
                        l.push(serde_json::json!({"name": "gps-accuracy", "value": g}));
                    }
                    engine_opts::parse(&serde_json::Value::Array(l)).0
                }
            };
            let sink = move |p: f32, m: &str| {
                let mut o = std::io::stdout().lock();
                let _ = if machine { writeln!(o, "{p:.1}\t{m}") } else { writeln!(o, "{p:>5.1}%  {m}") };
            };
            let run = || -> Result<()> {
                let imgs = skyloom_engine::pipeline::list_images(&photos)?;
                skyloom_engine::pipeline::run(&imgs, gcp.as_deref(), &output, &opt, &sink)
            };
            match run() {
                Err(e) if machine => {
                    println!("error\t{e:#}");
                    std::process::exit(1);
                }
                r => r,
            }
        }
        Cmd::Password { username, data } => {
            std::fs::create_dir_all(&data)?;
            let db = db::Db::open(&data.join("skyloom.db"))?;
            eprint!("New password for {username}: ");
            let mut p = String::new();
            std::io::stdin().read_line(&mut p)?;
            let p = p.trim_end_matches(['\r', '\n']);
            auth::check_new(&username, p).map_err(|e| anyhow::anyhow!(e.1))?;
            let h = auth::hash(p)?;
            match db.login(&username)? {
                Some((u, _)) => db.set_password(u.id, &h)?,
                None => {
                    db.add_user(&username, &h, true)?;
                }
            }
            eprintln!("Password saved.");
            Ok(())
        }
    }
}

async fn serve(data: PathBuf, listen: SocketAddr, jobs: usize, cache: usize) -> Result<()> {
    for d in ["tasks", "exports", "trash"] {
        std::fs::create_dir_all(data.join(d)).with_context(|| format!("cannot write to {}", data.display()))?;
    }
    let data = data.canonicalize()?;
    // Leftovers from the previous run.
    for d in ["exports", "trash"] {
        for e in std::fs::read_dir(data.join(d))?.flatten() {
            let _ = std::fs::remove_file(e.path()).or_else(|_| std::fs::remove_dir_all(e.path()));
        }
    }
    let db = db::Db::open(&data.join("skyloom.db"))?;
    let app = Arc::new(web::Inner::new(db, data, jobs, cache)?);
    let l = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("cannot listen on {listen}"))?;
    println!("Skyloom is running at http://{}", l.local_addr()?);
    if app.db.user_count()? == 0 {
        println!("Open it in a browser to create the administrator account.");
    }
    tokio::spawn(jobs::scheduler(app.clone()));
    let svc = tower_http::normalize_path::NormalizePathLayer::trim_trailing_slash().layer(web::router(app));
    axum::serve(l, axum::ServiceExt::<axum::extract::Request>::into_make_service(svc)).with_graceful_shutdown(stop()).await?;
    Ok(())
}

async fn stop() {
    let c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut t = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
        tokio::select! { _ = c => {}, _ = t.recv() => {} }
    }
    #[cfg(not(unix))]
    c.await.ok();
    // Do not wait for open downloads.
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        std::process::exit(0);
    });
}
