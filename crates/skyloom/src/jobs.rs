//! Running tasks: the built-in engine in a child process, or a remote
//! NodeODM-compatible server.
use crate::{
    db::{status, Node, Task},
    engine_opts,
    web::{App, Inner},
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use skyloom_geo::{Crs, Tiff, Transformer};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{watch, Notify},
};

/// Files offered for download: public name, path inside the results.
pub const ASSETS: &[(&str, &str)] = &[
    ("orthophoto.tif", "odm_orthophoto/odm_orthophoto.tif"),
    ("dsm.tif", "odm_dem/dsm.tif"),
    ("dtm.tif", "odm_dem/dtm.tif"),
    ("georeferenced_model.laz", "odm_georeferencing/odm_georeferenced_model.laz"),
    ("textured_model.glb", "odm_texturing/odm_textured_model_geo.glb"),
    ("cameras.json", "cameras.json"),
    ("shots.geojson", "odm_report/shots.geojson"),
    ("stats.json", "odm_report/stats.json"),
    ("report.pdf", "odm_report/report.pdf"),
];

#[derive(Default)]
pub struct Jobs {
    pub wake: Notify,
    /// Cancel switches of running tasks.
    live: Mutex<HashMap<String, watch::Sender<bool>>>,
}

impl Inner {
    pub fn task_dir(&self, id: &str) -> PathBuf {
        self.data.join("tasks").join(id)
    }
    pub fn images_dir(&self, id: &str) -> PathBuf {
        self.task_dir(id).join("images")
    }
    pub fn assets_dir(&self, id: &str) -> PathBuf {
        self.task_dir(id).join("assets")
    }
    pub fn log_path(&self, id: &str) -> PathBuf {
        self.task_dir(id).join("log.txt")
    }
    pub fn log(&self, id: &str, line: &str) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.log_path(id)) {
            let _ = writeln!(f, "{line}");
        }
    }
}

pub fn cancel(app: &App, id: &str) -> Result<bool> {
    if let Some(s) = app.jobs.live.lock().unwrap().get(id) {
        s.send_replace(true);
    }
    let ended = app.db.end_task(id, status::CANCELED, "")?;
    app.jobs.wake.notify_one();
    Ok(ended)
}

/// Starts queued tasks whenever something changes.
pub async fn scheduler(app: App) {
    match app.db.recover() {
        Ok(v) => {
            for t in v {
                launch(&app, t, None);
            }
        }
        Err(e) => eprintln!("could not resume tasks: {e:#}"),
    }
    let mut last_poll = 0;
    loop {
        if crate::db::now() - last_poll > 60 {
            last_poll = crate::db::now();
            for n in app.db.nodes().unwrap_or_default().into_iter().filter(|n| !n.local) {
                let app = app.clone();
                tokio::spawn(async move { refresh_node(&app, &n).await.ok() });
            }
        }
        if let Err(e) = dispatch(&app) {
            eprintln!("scheduler: {e:#}");
        }
        tokio::select! {
            _ = app.jobs.wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
        }
    }
}

fn dispatch(app: &App) -> Result<()> {
    let nodes = app.db.nodes()?;
    for t in app.db.queued()? {
        let node = match t.node_id.and_then(|id| nodes.iter().find(|n| n.id == id)) {
            Some(n) => n,
            None => nodes.iter().find(|n| n.local).context("no built-in engine")?,
        };
        // The engine uses all cores, so tasks run one after another.
        if node.local && app.db.nodes()?.iter().any(|n| n.local) && running_local(app, node.id) >= app.parallel {
            continue;
        }
        if app.db.claim(&t.id, node.id)? {
            let t = app.db.task(&t.id)?.context("task vanished")?;
            launch(app, t, Some(node.clone()));
        }
    }
    Ok(())
}

fn running_local(app: &App, node: i64) -> usize {
    let live: Vec<String> = app.jobs.live.lock().unwrap().keys().cloned().collect();
    live.iter().filter(|id| app.db.task(id).ok().flatten().is_some_and(|t| t.node_id == Some(node))).count()
}

fn launch(app: &App, t: Task, node: Option<Node>) {
    let (tx, rx) = watch::channel(false);
    app.jobs.live.lock().unwrap().insert(t.id.clone(), tx);
    let app = app.clone();
    tokio::spawn(async move {
        let id = t.id.clone();
        let r = async {
            let node = match node {
                Some(n) => n,
                None => t.node_id.and_then(|n| app.db.node(n).ok().flatten()).context("the processing node was removed")?,
            };
            if node.local { local(&app, &t, rx).await } else { remote(&app, &t, &node, rx).await }
        }
        .await;
        let r = match r {
            Ok(true) => finish(&app, &id).await,
            Ok(false) => {
                app.log(&id, "Canceled");
                Ok(())
            }
            Err(e) => Err(e),
        };
        if let Err(e) = r {
            let msg = format!("{e:#}");
            app.log(&id, &format!("Failed: {msg}"));
            let _ = app.db.end_task(&id, status::FAILED, &msg);
        }
        app.jobs.live.lock().unwrap().remove(&id);
        app.jobs.wake.notify_one();
    });
}

fn is_gcp(p: &Path) -> bool {
    let n = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    n.ends_with(".txt") && !["geo.txt", "image_groups.txt", "align.txt"].contains(&n.as_str())
}

async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|s| *s).await;
}

/// Returns false if canceled.
async fn local(app: &App, t: &Task, mut stop: watch::Receiver<bool>) -> Result<bool> {
    let dir = app.images_dir(&t.id);
    let work = app.task_dir(&t.id).join("working");
    let _ = tokio::fs::remove_dir_all(&work).await;
    let (opt, ignored) = engine_opts::parse(&t.options);
    let _ = std::fs::write(app.log_path(&t.id), "");
    if !ignored.is_empty() {
        app.log(&t.id, &format!("Options with no effect on the built-in engine: {}", ignored.join(", ")));
    }
    let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
    cmd.arg("process").arg(&dir).arg("--output").arg(&work).arg("--settings").arg(serde_json::to_string(&opt)?).arg("--machine");
    let gcp = std::fs::read_dir(&dir)?.filter_map(|e| Some(e.ok()?.path())).find(|p| is_gcp(p));
    if let Some(g) = gcp {
        cmd.arg("--gcp").arg(g);
    }
    // Stay responsive for people using the site while a job runs.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::nice(10);
            // Never outlive the server, even if it crashes.
            #[cfg(target_os = "linux")]
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn().context("cannot start the engine")?;
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut err = BufReader::new(child.stderr.take().unwrap()).lines();
    let tail = tokio::spawn(async move {
        let mut keep: Vec<String> = vec![];
        while let Ok(Some(l)) = err.next_line().await {
            keep.push(l);
            if keep.len() > 30 {
                keep.remove(0);
            }
        }
        keep
    });
    let mut problem = String::new();
    let mut saved = std::time::Instant::now();
    loop {
        tokio::select! {
            l = out.next_line() => match l? {
                Some(l) => {
                    if let Some(e) = l.strip_prefix("error\t") {
                        problem = e.to_string();
                    } else if let Some((p, m)) = l.split_once('\t') {
                        app.log(&t.id, m);
                        if saved.elapsed().as_millis() > 300 {
                            saved = std::time::Instant::now();
                            app.db.progress(&t.id, p.parse::<f64>().unwrap_or(0.0) / 100.0)?;
                        }
                    }
                }
                None => break,
            },
            _ = stopped(&mut stop) => {
                child.kill().await.ok();
                tokio::fs::remove_dir_all(&work).await.ok();
                return Ok(false);
            }
        }
    }
    let st = child.wait().await?;
    if !st.success() {
        tokio::fs::remove_dir_all(&work).await.ok();
        if problem.is_empty() {
            let keep = tail.await.unwrap_or_default();
            keep.iter().for_each(|l| app.log(&t.id, l));
            #[cfg(unix)]
            if std::os::unix::process::ExitStatusExt::signal(&st) == Some(9) {
                bail!("The engine ran out of memory. Try the fast quality setting, or fewer photos.");
            }
            bail!("The engine stopped unexpectedly ({st})");
        }
        bail!("{problem}");
    }
    let done = app.assets_dir(&t.id);
    let _ = tokio::fs::remove_dir_all(&done).await;
    tokio::fs::rename(&work, &done).await?;
    Ok(true)
}

/// Records what a finished task produced.
pub async fn finish(app: &App, id: &str) -> Result<()> {
    let (a, i) = (app.clone(), id.to_string());
    tokio::task::spawn_blocking(move || catalog(&a, &i)).await??;
    app.db.end_task(id, status::COMPLETED, "")?;
    Ok(())
}

pub fn catalog(app: &App, id: &str) -> Result<()> {
    let dir = app.assets_dir(id);
    let found: Vec<&str> = ASSETS.iter().filter(|a| dir.join(a.1).is_file()).map(|a| a.0).collect();
    ensure!(!found.is_empty(), "No results were found");
    let mut list = vec!["all.zip"];
    list.extend(found);
    let (mut extent, mut epsg) = (Value::Null, None);
    for p in ["odm_orthophoto/odm_orthophoto.tif", "odm_dem/dsm.tif", "odm_dem/dtm.tif"] {
        if let Ok(t) = Tiff::open(dir.join(p)) {
            if let (Some(b), Some(c)) = (t.bounds(), &t.crs) {
                epsg = c.epsg;
                if let Some(b) = Transformer::new(c, &Crs::wgs84()).bounds(b) {
                    extent = json!(b);
                }
                break;
            }
        }
    }
    let raw = skyloom_engine::output::read_json(&dir.join("odm_report/stats.json")).unwrap_or(json!({}));
    let rec = &raw["reconstruction_statistics"];
    let points = if raw["point_cloud_statistics"]["dense"].as_bool().unwrap_or(false) {
        raw["point_cloud_statistics"]["stats"]["statistic"][0]["count"].clone()
    } else {
        rec["reconstructed_points_count"].clone()
    };
    let stats = json!({
        "pointcloud": {"points": points},
        "gsd": raw["odm_processing_statistics"]["average_gsd"],
        "area": raw["processing_statistics"]["area"],
        "start_date": raw["processing_statistics"]["start_date"], "end_date": raw["processing_statistics"]["end_date"],
        "photos_placed": rec["reconstructed_shots_count"], "photos_total": rec["initial_shots_count"],
        "reprojection_error": rec["reprojection_error_pixels"],
        "gps_errors": raw["gps_errors"], "gcp_errors": raw["gcp_errors"],
    });
    app.db.set_results(id, &json!(list), &extent, epsg, &stats, dir_size(&app.task_dir(id)) as i64)?;
    Ok(())
}

pub fn dir_size(p: &Path) -> u64 {
    std::fs::read_dir(p).map_or(0, |d| {
        d.flatten()
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => dir_size(&e.path()),
                Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
                _ => 0,
            })
            .sum()
    })
}

// NodeODM client

pub fn node_url(n: &Node, path: &str) -> String {
    let scheme = if n.port == 443 { "https" } else { "http" };
    format!("{scheme}://{}:{}{path}", n.hostname, n.port)
}

async fn call(app: &App, n: &Node, rb: reqwest::RequestBuilder) -> Result<Value> {
    let rb = if n.token.is_empty() { rb } else { rb.query(&[("token", &n.token)]) };
    let _ = app;
    let r = rb.send().await.map_err(|e| anyhow!("cannot reach the processing node: {}", e.without_url()))?;
    let st = r.status();
    let v: Value = r.json().await.map_err(|_| anyhow!("the processing node gave an unexpected answer ({st})"))?;
    if let Some(e) = v["error"].as_str() {
        bail!("processing node: {e}");
    }
    ensure!(st.is_success(), "the processing node answered {st}");
    Ok(v)
}

pub async fn refresh_node(app: &App, n: &Node) -> Result<()> {
    let t = Duration::from_secs(8);
    let info = call(app, n, app.http.get(node_url(n, "/info")).timeout(t)).await?;
    let options = call(app, n, app.http.get(node_url(n, "/options")).timeout(t)).await?;
    app.db.seen_node(n.id, &info, &options)?;
    Ok(())
}

async fn remote(app: &App, t: &Task, n: &Node, mut stop: watch::Receiver<bool>) -> Result<bool> {
    let mut uuid = t.remote.clone();
    if uuid.is_empty() {
        let _ = std::fs::write(app.log_path(&t.id), "");
        app.log(&t.id, &format!("Sending photos to {}:{}", n.hostname, n.port));
        // The viewer needs a GLB model, which these servers only make on request.
        let mut opts = t.options.as_array().cloned().unwrap_or_default();
        let known = n.options.as_array().is_some_and(|o| o.iter().any(|o| o["name"] == "gltf"));
        if known && !opts.iter().any(|o| o["name"] == "gltf") {
            opts.push(json!({"name": "gltf", "value": true}));
        }
        let form = reqwest::multipart::Form::new().text("name", t.name.clone()).text("options", Value::Array(opts).to_string());
        let v = call(app, n, app.http.post(node_url(n, "/task/new/init")).multipart(form)).await?;
        uuid = v["uuid"].as_str().context("the processing node returned no task id")?.to_string();
        app.db.set_remote(&t.id, &uuid)?;
        let mut files: Vec<PathBuf> = std::fs::read_dir(app.images_dir(&t.id))?.filter_map(|e| Some(e.ok()?.path())).filter(|p| p.is_file()).collect();
        files.sort();
        let total = files.len();
        let send = |p: PathBuf| {
            let (app, n, uuid) = (app.clone(), n.clone(), uuid.clone());
            async move {
                let mut wait = 1;
                loop {
                    let f = tokio::fs::File::open(&p).await?;
                    let len = f.metadata().await?.len();
                    let part = reqwest::multipart::Part::stream_with_length(reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(f)), len)
                        .file_name(p.file_name().unwrap_or_default().to_string_lossy().into_owned());
                    let form = reqwest::multipart::Form::new().part("images", part);
                    match call(&app, &n, app.http.post(node_url(&n, &format!("/task/new/upload/{uuid}"))).multipart(form)).await {
                        Ok(_) => return Ok::<_, anyhow::Error>(()),
                        Err(e) if wait > 16 => return Err(e),
                        Err(_) => {
                            tokio::time::sleep(Duration::from_secs(wait)).await;
                            wait *= 2;
                        }
                    }
                }
            }
        };
        let mut up = futures_util::stream::iter(files.into_iter().map(send)).buffer_unordered(4);
        let mut k = 0;
        loop {
            tokio::select! {
                r = up.next() => match r {
                    Some(r) => { r?; k += 1; app.db.progress(&t.id, 0.05 * k as f64 / total.max(1) as f64)?; }
                    None => break,
                },
                _ = stopped(&mut stop) => { forget(app, n, &uuid).await; return Ok(false); }
            }
        }
        call(app, n, app.http.post(node_url(n, &format!("/task/new/commit/{uuid}")))).await?;
    }
    let mut line = std::fs::read_to_string(app.log_path(&t.id)).map_or(0, |s| s.lines().count().saturating_sub(1));
    let mut misses = 0;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = stopped(&mut stop) => { forget(app, n, &uuid).await; return Ok(false); }
        }
        let info = match call(app, n, app.http.get(node_url(n, &format!("/task/{uuid}/info"))).timeout(Duration::from_secs(20))).await {
            Ok(v) => v,
            Err(e) => {
                // Ride out restarts and network trouble for about half an hour.
                misses += 1;
                if misses > 600 {
                    return Err(e);
                }
                continue;
            }
        };
        misses = 0;
        if let Ok(o) = call(app, n, app.http.get(node_url(n, &format!("/task/{uuid}/output?line={line}")))).await {
            let lines: Vec<&str> = o.as_array().into_iter().flatten().filter_map(|l| l.as_str()).collect();
            line += lines.len();
            if !lines.is_empty() {
                app.log(&t.id, &lines.join("\n"));
            }
        }
        app.db.progress(&t.id, 0.05 + 0.9 * info["progress"].as_f64().unwrap_or(0.0) / 100.0)?;
        match info["status"]["code"].as_i64() {
            Some(status::FAILED) => bail!("{}", info["status"]["errorMessage"].as_str().unwrap_or("Processing failed. See the log for details.")),
            Some(status::CANCELED) => bail!("The task was canceled on the processing node"),
            Some(status::COMPLETED) => break,
            _ => {}
        }
    }
    app.log(&t.id, "Downloading results");
    let zip = app.task_dir(&t.id).join("all.zip.partial");
    let mut rb = app.http.get(node_url(n, &format!("/task/{uuid}/download/all.zip")));
    if !n.token.is_empty() {
        rb = rb.query(&[("token", &n.token)]);
    }
    let r = rb.send().await.map_err(|e| anyhow!("download failed: {}", e.without_url()))?;
    ensure!(r.status().is_success(), "the processing node refused the download ({})", r.status());
    let mut s = r.bytes_stream();
    let mut f = tokio::fs::File::create(&zip).await?;
    loop {
        tokio::select! {
            c = s.next() => match c {
                Some(c) => f.write_all(&c.map_err(|e| anyhow!("download failed: {}", e.without_url()))?).await?,
                None => break,
            },
            _ = stopped(&mut stop) => { forget(app, n, &uuid).await; tokio::fs::remove_file(&zip).await.ok(); return Ok(false); }
        }
    }
    f.flush().await?;
    drop(f);
    let dst = app.assets_dir(&t.id);
    let z = zip.clone();
    tokio::task::spawn_blocking(move || unpack(&z, &dst)).await??;
    tokio::fs::remove_file(&zip).await.ok();
    forget(app, n, &uuid).await;
    Ok(true)
}

async fn forget(app: &App, n: &Node, uuid: &str) {
    for p in ["/task/cancel", "/task/remove"] {
        let _ = call(app, n, app.http.post(node_url(n, p)).json(&json!({"uuid": uuid})).timeout(Duration::from_secs(20))).await;
    }
}

/// Extracts a results archive, refusing paths that leave the target.
pub fn unpack(zip: &Path, dst: &Path) -> Result<()> {
    let tmp = dst.with_extension("unpacking");
    let _ = std::fs::remove_dir_all(&tmp);
    let mut z = zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(zip)?)).map_err(|_| anyhow!("The file is not a valid zip archive"))?;
    let free = free_space(dst.parent().unwrap_or(dst));
    let mut total = 0u64;
    let r = (|| -> Result<()> {
        for i in 0..z.len() {
            let mut e = z.by_index(i)?;
            let Some(rel) = e.enclosed_name() else { bail!("The archive contains an unsafe path") };
            if e.is_symlink() {
                continue;
            }
            let p = tmp.join(rel);
            if e.is_dir() {
                std::fs::create_dir_all(&p)?;
                continue;
            }
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            // Count real bytes; sizes in the archive can lie.
            let mut f = std::fs::File::create(&p)?;
            total += std::io::copy(&mut std::io::Read::take(&mut e, free.saturating_sub(total).max(1)), &mut f)?;
            ensure!(total < free, "There is not enough disk space to unpack this archive");
        }
        Ok(())
    })();
    if let Err(e) = r {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    // Some archives wrap everything in one folder.
    let mut root = tmp.clone();
    let top: Vec<_> = std::fs::read_dir(&tmp)?.flatten().collect();
    if top.len() == 1 && top[0].path().is_dir() && !ASSETS.iter().any(|a| tmp.join(a.1).exists()) {
        root = top[0].path();
    }
    let _ = std::fs::remove_dir_all(dst);
    std::fs::rename(&root, dst)?;
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

pub fn free_space(p: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) {
            // SAFETY: `c` is a valid C string and `s` is plain data filled by the call.
            unsafe {
                let mut s: libc::statvfs = std::mem::zeroed();
                if libc::statvfs(c.as_ptr(), &mut s) == 0 {
                    return s.f_bavail as u64 * s.f_frsize as u64;
                }
            }
        }
    }
    u64::MAX
}
