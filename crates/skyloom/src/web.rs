//! HTTP routes. Paths and JSON fields match WebODM's public API where the
//! feature exists in both, so scripts written for it keep working.
use crate::{
    auth::{self, Me, Who},
    db::{status, Db, Node, Project, Task, User},
    engine_opts, jobs,
    measure,
    tiles::{Rasters, Style},
};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, FromRequest, Multipart, Path as P, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;

pub struct Inner {
    pub db: Db,
    pub data: PathBuf,
    pub jobs: jobs::Jobs,
    pub rasters: Rasters,
    pub http: reqwest::Client,
    pub throttle: auth::Throttle,
    pub dummy_hash: String,
    /// Local tasks to run at once.
    pub parallel: usize,
    exports: Mutex<HashMap<String, Export>>,
    building: tokio::sync::Mutex<()>,
}
pub type App = Arc<Inner>;

#[derive(Clone)]
struct Export {
    user: Option<i64>,
    file: PathBuf,
    name: String,
    state: Option<Result<(), String>>,
    at: i64,
}

impl Inner {
    pub fn new(db: Db, data: PathBuf, parallel: usize, cache_mb: usize) -> anyhow::Result<Self> {
        Ok(Self {
            db,
            data,
            jobs: Default::default(),
            rasters: Rasters::new(cache_mb << 20),
            http: reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(8)).build()?,
            throttle: Default::default(),
            dummy_hash: auth::hash("not a real password")?,
            parallel,
            exports: Default::default(),
            building: Default::default(),
        })
    }
}

/// An error with the status and message to show.
#[derive(Debug)]
pub struct Fail(pub u16, pub String);
pub type Res<T> = Result<T, Fail>;

impl Fail {
    pub fn bad(m: impl Into<String>) -> Self {
        Fail(400, m.into())
    }
    pub fn missing() -> Self {
        Fail(404, "Not found".into())
    }
}
impl<E: Into<anyhow::Error>> From<E> for Fail {
    fn from(e: E) -> Self {
        let e = e.into();
        eprintln!("internal error: {e:#}");
        Fail(500, "Something went wrong on the server. See its log for details.".into())
    }
}
impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (StatusCode::from_u16(self.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(json!({"detail": self.1}))).into_response()
    }
}

/// Runs CPU-heavy work off the async threads; its errors are the user's to read.
async fn heavy<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> Res<T> {
    tokio::task::spawn_blocking(f).await?.map_err(|e| Fail::bad(format!("{e:#}")))
}

pub fn router(app: App) -> Router {
    let t = "/api/projects/{p}/tasks/{t}";
    let r = Router::new()
        .route("/api/setup", get(setup_state).post(setup))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/token-auth", post(token_auth))
        .route("/api/me", get(me))
        .route("/api/me/password", post(my_password))
        .route("/api/users", get(users))
        .route("/api/admin/users", get(admin_users).post(add_user))
        .route("/api/admin/users/{id}", post(edit_user).delete(delete_user))
        .route("/api/projects", get(projects).post(add_project))
        .route("/api/projects/{p}", get(one_project).patch(edit_project).put(edit_project).delete(delete_project))
        .route("/api/projects/{p}/shares", get(shares).post(set_share))
        .route("/api/projects/{p}/tasks", get(tasks).post(add_task))
        .route("/api/projects/{p}/tasks/import", post(import))
        .route(t, get(one_task).patch(edit_task).put(edit_task).delete(delete_task))
        .route(&format!("{t}/upload"), post(upload))
        .route(&format!("{t}/commit"), post(commit))
        .route(&format!("{t}/cancel"), post(cancel))
        .route(&format!("{t}/restart"), post(restart))
        .route(&format!("{t}/remove"), post(delete_task))
        .route(&format!("{t}/output"), get(output))
        .route(&format!("{t}/download/{{asset}}"), get(download))
        .route(&format!("{t}/assets/{{*path}}"), get(asset))
        .route(&format!("{t}/thumbnail"), get(thumbnail))
        .route(&format!("{t}/images"), get(images))
        .route(&format!("{t}/images/thumbnail/{{name}}"), get(image_thumb))
        .route(&format!("{t}/images/download/{{name}}"), get(image_file))
        .route(&format!("{t}/3d/cloud"), get(cloud))
        .route(&format!("{t}/textured_model"), get(model))
        .route(&format!("{t}/measure/volume"), post(volume))
        .route(&format!("{t}/measure/profile"), post(profile))
        .route(&format!("{t}/{{layer}}/contours"), get(contours))
        .route(&format!("{t}/{{layer}}/tiles.json"), get(tile_json))
        .route(&format!("{t}/{{layer}}/bounds"), get(bounds))
        .route(&format!("{t}/{{layer}}/metadata"), get(metadata))
        .route(&format!("{t}/{{layer}}/tiles/{{z}}/{{x}}/{{y}}"), get(tile))
        .route(&format!("{t}/{{layer}}/export"), post(export))
        .route("/api/workers/check/{id}", get(export_check))
        .route("/api/workers/get/{id}", get(export_get))
        .route("/api/processingnodes", get(nodes).post(add_node))
        .route("/api/processingnodes/options", get(all_options))
        .route("/api/processingnodes/{id}", get(one_node).delete(delete_node))
        .route("/api/presets", get(presets).post(add_preset))
        .route("/api/presets/{id}", delete(delete_preset))
        .route("/health", get(|| async { "ok" }))
        .route("/api/{*rest}", get(|| async { Fail::missing() }))
        .fallback(get(crate::ui::serve));
    let compress = tower_http::compression::CompressionLayer::new().compress_when(
        tower_http::compression::predicate::Predicate::and(
            tower_http::compression::predicate::SizeAbove::new(1024),
            |_: StatusCode, _: axum::http::Version, h: &HeaderMap, _: &axum::http::Extensions| {
                let ty = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
                !h.contains_key(header::CONTENT_RANGE) && (ty.starts_with("text/") || ty.contains("json") || ty.contains("javascript") || ty.contains("svg"))
            },
        ),
    );
    r.layer(DefaultBodyLimit::disable()).layer(compress).layer(axum::middleware::map_response(harden)).with_state(app)
}

async fn harden(mut r: Response) -> Response {
    let h = r.headers_mut();
    for (k, v) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "same-origin"),
        ("x-frame-options", "SAMEORIGIN"),
    ] {
        h.entry(k).or_insert(HeaderValue::from_static(v));
    }
    r
}

/// Accepts JSON or form bodies.
struct Any(Value);
impl<S: Send + Sync> FromRequest<S> for Any {
    type Rejection = Fail;
    async fn from_request(r: Request, s: &S) -> Result<Self, Fail> {
        let ty = r.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if ty.starts_with("multipart/") {
            let mut m = Multipart::from_request(r, s).await.map_err(|e| Fail::bad(e.body_text()))?;
            let mut o = serde_json::Map::new();
            while let Some(f) = m.next_field().await.map_err(|e| Fail::bad(e.body_text()))? {
                let k = f.name().unwrap_or("").to_string();
                o.insert(k, Value::String(text(f).await?));
            }
            return Ok(Any(Value::Object(o)));
        }
        let b = axum::body::to_bytes(r.into_body(), 4 << 20).await.map_err(|_| Fail(413, "The request is too large".into()))?;
        if b.is_empty() {
            return Ok(Any(json!({})));
        }
        if ty.starts_with("application/x-www-form-urlencoded") {
            let q: Query<HashMap<String, String>> =
                Query::try_from_uri(&format!("/?{}", String::from_utf8_lossy(&b)).parse::<Uri>()?).map_err(|e| Fail::bad(e.body_text()))?;
            return Ok(Any(json!(q.0)));
        }
        serde_json::from_slice(&b).map(Any).map_err(|e| Fail::bad(format!("The request is not valid JSON: {e}")))
    }
}

async fn text(mut f: axum::extract::multipart::Field<'_>) -> Res<String> {
    let mut b = vec![];
    while let Some(c) = f.chunk().await.map_err(|e| Fail::bad(e.body_text()))? {
        b.extend_from_slice(&c);
        if b.len() > 4 << 20 {
            return Err(Fail(413, "A form field is too large".into()));
        }
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

impl Any {
    fn str(&self, k: &str) -> Option<String> {
        self.0[k].as_str().map(|s| s.trim().to_string())
    }
    fn flag(&self, k: &str) -> Option<bool> {
        self.0[k].as_bool().or_else(|| self.0[k].as_str().map(|s| ["true", "1", "on"].contains(&s.to_lowercase().as_str())))
    }
    fn int(&self, k: &str) -> Option<i64> {
        self.0[k].as_i64().or_else(|| self.0[k].as_str()?.trim().parse().ok())
    }
    /// A JSON value, or a string holding one.
    fn json(&self, k: &str) -> Option<Value> {
        match &self.0[k] {
            Value::Null => None,
            Value::String(s) => serde_json::from_str(s).ok(),
            v => Some(v.clone()),
        }
    }
}

fn clean_options(v: Option<Value>) -> Res<Value> {
    let v = v.unwrap_or(json!([]));
    let a = v.as_array().ok_or_else(|| Fail::bad("options must be a list"))?;
    if a.len() > 200 || a.iter().any(|o| !o["name"].is_string()) {
        return Err(Fail::bad("Each option needs a name and a value"));
    }
    Ok(Value::Array(a.iter().map(|o| json!({"name": o["name"], "value": o["value"]})).collect()))
}

fn short(s: Option<String>, max: usize) -> String {
    s.unwrap_or_default().chars().take(max).collect()
}

// Accounts

async fn setup_state(State(app): State<App>) -> Res<Json<Value>> {
    Ok(Json(json!({"needed": app.db.user_count()? == 0})))
}

async fn setup(State(app): State<App>, h: HeaderMap, a: Any) -> Res<Response> {
    let (n, p) = (a.str("username").unwrap_or_default(), a.0["password"].as_str().unwrap_or("").to_string());
    auth::check_new(&n, &p)?;
    if app.db.user_count()? > 0 {
        return Err(Fail(403, "This server is already set up".into()));
    }
    let hash = tokio::task::spawn_blocking(move || auth::hash(&p)).await??;
    if !app.db.first_user(&n, &hash)? {
        return Err(Fail(403, "This server is already set up".into()));
    }
    let u = app.db.login(&n)?.ok_or_else(Fail::missing)?.0;
    app.db.add_project("First project", "", u.id)?;
    let t = auth::open_session(&app, &u)?;
    Ok(([(header::SET_COOKIE, auth::cookie(&t, &h))], Json(json!(u))).into_response())
}

async fn login(State(app): State<App>, h: HeaderMap, a: Any) -> Res<Response> {
    let (u, t) = auth::sign_in(&app, &a.str("username").unwrap_or_default(), a.0["password"].as_str().unwrap_or("")).await?;
    Ok(([(header::SET_COOKIE, auth::cookie(&t, &h))], Json(json!(u))).into_response())
}

async fn token_auth(State(app): State<App>, a: Any) -> Res<Json<Value>> {
    let (_, t) = auth::sign_in(&app, &a.str("username").unwrap_or_default(), a.0["password"].as_str().unwrap_or("")).await?;
    Ok(Json(json!({"token": t})))
}

async fn logout(State(app): State<App>, Me(_): Me, h: HeaderMap) -> Res<Response> {
    if let Some(t) = auth::cookie_token(&h) {
        app.db.end_session(&auth::digest(&t))?;
    }
    Ok(([(header::SET_COOKIE, auth::cookie("", &h))], Json(json!({"success": true}))).into_response())
}

async fn me(Me(u): Me) -> Json<Value> {
    Json(json!({"id": u.id, "username": u.username, "is_superuser": u.admin, "version": env!("CARGO_PKG_VERSION")}))
}

async fn my_password(State(app): State<App>, Me(u): Me, h: HeaderMap, a: Any) -> Res<Response> {
    let new = a.0["password"].as_str().unwrap_or("").to_string();
    auth::check_new(&u.username, &new)?;
    auth::sign_in(&app, &u.username, a.0["current"].as_str().unwrap_or("")).await.map_err(|e| if e.0 == 400 { Fail::bad("The current password is wrong") } else { e })?;
    let hash = tokio::task::spawn_blocking(move || auth::hash(&new)).await??;
    app.db.set_password(u.id, &hash)?;
    let t = auth::open_session(&app, &u)?;
    Ok(([(header::SET_COOKIE, auth::cookie(&t, &h))], Json(json!({"success": true}))).into_response())
}

/// Names only, so that people can share projects with each other.
async fn users(State(app): State<App>, Me(_): Me) -> Res<Json<Value>> {
    Ok(Json(app.db.users()?.iter().map(|u| json!({"id": u.id, "username": u.username})).collect()))
}
async fn admin_users(State(app): State<App>, Me(u): Me) -> Res<Json<Value>> {
    auth::admin(&u)?;
    Ok(Json(json!(app.db.users()?)))
}
async fn add_user(State(app): State<App>, Me(u): Me, a: Any) -> Res<Response> {
    auth::admin(&u)?;
    let (n, p) = (a.str("username").unwrap_or_default(), a.0["password"].as_str().unwrap_or("").to_string());
    auth::check_new(&n, &p)?;
    let hash = tokio::task::spawn_blocking(move || auth::hash(&p)).await??;
    let id = app.db.add_user(&n, &hash, a.flag("is_superuser").unwrap_or(false)).map_err(|e| Fail::bad(e.to_string()))?;
    app.db.add_project("First project", "", id)?;
    Ok((StatusCode::CREATED, Json(json!(app.db.user(id)?))).into_response())
}
async fn edit_user(State(app): State<App>, Me(u): Me, P(id): P<i64>, a: Any) -> Res<Json<Value>> {
    auth::admin(&u)?;
    let t = app.db.user(id)?.ok_or_else(Fail::missing)?;
    if let Some(p) = a.0["password"].as_str().filter(|p| !p.is_empty()).map(str::to_string) {
        auth::check_new(&t.username, &p)?;
        let hash = tokio::task::spawn_blocking(move || auth::hash(&p)).await??;
        app.db.set_password(id, &hash)?;
    }
    if let Some(ad) = a.flag("is_superuser") {
        if !ad && t.admin && app.db.admins()? < 2 {
            return Err(Fail::bad("There must be at least one administrator"));
        }
        app.db.set_admin(id, ad)?;
    }
    Ok(Json(json!(app.db.user(id)?)))
}
async fn delete_user(State(app): State<App>, Me(u): Me, P(id): P<i64>) -> Res<StatusCode> {
    auth::admin(&u)?;
    if id == u.id {
        return Err(Fail::bad("You cannot delete your own account"));
    }
    let t = app.db.user(id)?.ok_or_else(Fail::missing)?;
    if app.db.projects(&User { admin: false, ..t })?.iter().any(|p| p.owner == id && !app.db.tasks(p.id).unwrap_or_default().is_empty()) {
        return Err(Fail::bad("This person still owns maps. Delete those projects first."));
    }
    app.db.delete_user(id)?;
    Ok(StatusCode::NO_CONTENT)
}

// Projects

fn project_json(app: &App, u: &User, p: &Project) -> Res<Value> {
    let edit = app.db.access(u, p)?.unwrap_or(false);
    let tasks = app.db.tasks(p.id)?;
    let mut perms = vec!["view"];
    if edit {
        perms.extend(["add", "change", "delete"]);
    }
    Ok(json!({"id": p.id, "name": p.name, "description": p.description, "created_at": p.created_at,
        "tasks": tasks.iter().map(|t| &t.id).collect::<Vec<_>>(), "permissions": perms, "owned": p.owner == u.id,
        "owner": app.db.user(p.owner)?.map(|u| u.username), "tags": []}))
}

async fn projects(State(app): State<App>, Me(u): Me) -> Res<Json<Value>> {
    let v: Res<Vec<Value>> = app.db.projects(&u)?.iter().map(|p| project_json(&app, &u, p)).collect();
    Ok(Json(json!(v?)))
}
async fn add_project(State(app): State<App>, Me(u): Me, a: Any) -> Res<Response> {
    let n = short(a.str("name"), 200);
    if n.is_empty() {
        return Err(Fail::bad("Give the project a name"));
    }
    let id = app.db.add_project(&n, &short(a.str("description"), 5000), u.id)?;
    let p = app.db.project(id)?.ok_or_else(Fail::missing)?;
    Ok((StatusCode::CREATED, Json(project_json(&app, &u, &p)?)).into_response())
}
async fn one_project(State(app): State<App>, Me(u): Me, P(p): P<i64>) -> Res<Json<Value>> {
    let p = auth::project(&app, &u, p, false)?;
    Ok(Json(project_json(&app, &u, &p)?))
}
async fn edit_project(State(app): State<App>, Me(u): Me, P(p): P<i64>, a: Any) -> Res<Json<Value>> {
    let p = auth::project(&app, &u, p, true)?;
    let n = a.str("name").filter(|n| !n.is_empty()).map_or(p.name.clone(), |n| short(Some(n), 200));
    app.db.edit_project(p.id, &n, &a.str("description").map_or(p.description.clone(), |d| short(Some(d), 5000)))?;
    let p = app.db.project(p.id)?.ok_or_else(Fail::missing)?;
    Ok(Json(project_json(&app, &u, &p)?))
}
fn owner_only(app: &App, u: &User, id: i64) -> Res<Project> {
    let p = auth::project(app, u, id, true)?;
    if p.owner != u.id && !u.admin {
        return Err(Fail(403, "Only the project's owner can do this".into()));
    }
    Ok(p)
}
async fn delete_project(State(app): State<App>, Me(u): Me, P(p): P<i64>) -> Res<StatusCode> {
    let p = owner_only(&app, &u, p)?;
    for t in app.db.tasks(p.id)? {
        erase(&app, &t.id).await?;
    }
    app.db.delete_project(p.id)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn shares(State(app): State<App>, Me(u): Me, P(p): P<i64>) -> Res<Json<Value>> {
    owner_only(&app, &u, p)?;
    Ok(Json(app.db.shares(p)?.iter().map(|s| json!({"id": s.0, "username": s.1, "can_edit": s.2})).collect()))
}
async fn set_share(State(app): State<App>, Me(u): Me, P(p): P<i64>, a: Any) -> Res<Json<Value>> {
    let pr = owner_only(&app, &u, p)?;
    let id = match (a.int("user"), a.str("username")) {
        (Some(i), _) => i,
        (_, Some(n)) => app.db.login(&n)?.ok_or(Fail::bad("There is no user with that name"))?.0.id,
        _ => return Err(Fail::bad("Say who to share with")),
    };
    if id == pr.owner || app.db.user(id)?.is_none() {
        return Err(Fail::bad("That person already owns the project"));
    }
    app.db.set_share(p, id, if a.flag("remove").unwrap_or(false) { None } else { Some(a.flag("can_edit").unwrap_or(false)) })?;
    shares(State(app), Me(u), P(p)).await
}

// Tasks

pub fn task_json(app: &App, t: &Task) -> Value {
    let node = t.node_id.and_then(|n| app.db.node(n).ok().flatten());
    let end = t.finished.unwrap_or_else(crate::db::now);
    json!({
        "id": t.id, "uuid": t.remote, "project": t.project_id, "name": t.name, "status": t.status, "last_error": t.error,
        "options": t.options, "processing_node": t.node_id, "processing_node_name": node.map(|n| if n.label.is_empty() { format!("{}:{}", n.hostname, n.port) } else { n.label }),
        "auto_processing_node": t.node_id.is_none(), "created_at": t.created_at, "pending_action": null,
        "processing_time": t.started.map_or(-1, |s| (end - s).max(0) * 1000), "running_progress": t.progress,
        "upload_progress": if t.partial { 0.0 } else { 1.0 }, "resize_progress": 0.0, "resize_to": -1,
        "images_count": t.images, "available_assets": t.assets, "public": t.public, "public_edit": false, "partial": t.partial,
        "statistics": t.stats, "extent": t.extent, "epsg": t.epsg, "size": t.size as f64 / 1048576.0, "can_rerun_from": [], "tags": [],
    })
}

async fn tasks(State(app): State<App>, Me(u): Me, P(p): P<i64>) -> Res<Json<Value>> {
    auth::project(&app, &u, p, false)?;
    Ok(Json(app.db.tasks(p)?.iter().map(|t| task_json(&app, t)).collect()))
}

/// Finds a task, or explains why not. Ids are UUIDs, so they are safe in paths.
fn find(app: &App, who: Option<&User>, p: i64, t: &str, edit: bool) -> Res<Task> {
    uuid::Uuid::parse_str(t).map_err(|_| Fail::missing())?;
    auth::task(app, who, p, t, edit)
}

async fn one_task(State(app): State<App>, Who(u): Who, P((p, t)): P<(i64, String)>) -> Res<Json<Value>> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let mut v = task_json(&app, &t);
    let edit = match &u {
        Some(u) => app.db.project(p)?.and_then(|p| app.db.access(u, &p).ok().flatten()).unwrap_or(false),
        None => false,
    };
    v["can_edit"] = json!(edit);
    Ok(Json(v))
}

fn file_name(raw: &str) -> Option<String> {
    let n = raw.rsplit(['/', '\\']).next()?.trim();
    let n: String = n.chars().filter(|c| !c.is_control() && !"<>:\"|?*".contains(*c)).collect();
    let ext = n.rsplit_once('.')?.1.to_ascii_lowercase();
    let ok = !n.starts_with('.') && n.len() <= 200 && ["jpg", "jpeg", "tif", "tiff", "dng", "txt", "json", "geojson"].contains(&ext.as_str());
    ok.then_some(n)
}

/// Streams uploaded files to disk and collects the other fields.
async fn receive(app: &App, id: &str, m: &mut Multipart) -> Res<(HashMap<String, String>, usize)> {
    let dir = app.images_dir(id);
    tokio::fs::create_dir_all(&dir).await?;
    let (mut fields, mut n) = (HashMap::new(), 0);
    while let Some(mut f) = m.next_field().await.map_err(|e| Fail::bad(e.body_text()))? {
        let key = f.name().unwrap_or("").to_string();
        let Some(raw) = f.file_name().map(str::to_string) else {
            fields.insert(key, text(f).await?);
            continue;
        };
        let name = file_name(&raw).ok_or_else(|| Fail::bad(format!("'{raw}' is not a supported file. Use JPEG or TIFF photos, or a text file with control points.")))?;
        let part = dir.join(format!(".{}.part", uuid::Uuid::new_v4()));
        let saved = async {
            let mut w = tokio::io::BufWriter::with_capacity(1 << 18, tokio::fs::File::create(&part).await?);
            while let Some(c) = f.chunk().await.map_err(|e| Fail::bad(e.body_text()))? {
                w.write_all(&c).await.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::StorageFull { Fail(507, "The server's disk is full".into()) } else { e.into() }
                })?;
            }
            w.flush().await?;
            Ok::<_, Fail>(())
        }
        .await;
        if let Err(e) = saved {
            tokio::fs::remove_file(&part).await.ok();
            return Err(e);
        }
        tokio::fs::rename(&part, dir.join(name)).await?;
        n += 1;
    }
    Ok((fields, n))
}

fn check_node(app: &App, id: Option<i64>) -> Res<Option<i64>> {
    match id {
        Some(i) if app.db.node(i)?.is_none() => Err(Fail::bad("That processing node does not exist")),
        i => Ok(i),
    }
}

async fn add_task(State(app): State<App>, Me(u): Me, P(p): P<i64>, h: HeaderMap, req: Request) -> Res<Response> {
    auth::project(&app, &u, p, true)?;
    let id = uuid::Uuid::new_v4().to_string();
    std::fs::create_dir_all(app.images_dir(&id))?;
    let multi = h.get(header::CONTENT_TYPE).is_some_and(|v| v.as_bytes().starts_with(b"multipart/"));
    let r = async {
        let a = if multi {
            let mut m = Multipart::from_request(req, &app).await.map_err(|e| Fail::bad(e.body_text()))?;
            Any(json!(receive(&app, &id, &mut m).await?.0))
        } else {
            Any::from_request(req, &app).await?
        };
        let node = if a.flag("auto_processing_node").unwrap_or(false) { None } else { check_node(&app, a.int("processing_node"))? };
        let name = short(a.str("name"), 200);
        let name = if name.is_empty() { format!("Map of {}", chrono::Utc::now().format("%-d %b %Y")) } else { name };
        app.db.add_task(&id, p, &name, &clean_options(a.json("options"))?, node)?;
        if !a.flag("partial").unwrap_or(false) {
            start(&app, &id)?;
        }
        Ok::<_, Fail>(())
    }
    .await;
    if let Err(e) = r {
        app.db.delete_task(&id)?;
        tokio::fs::remove_dir_all(app.task_dir(&id)).await.ok();
        return Err(e);
    }
    let t = app.db.task(&id)?.ok_or_else(Fail::missing)?;
    Ok((StatusCode::CREATED, Json(task_json(&app, &t))).into_response())
}

/// Queues a task if it has enough photos.
fn start(app: &App, id: &str) -> Res<()> {
    let d = app.images_dir(id);
    let photos = std::fs::read_dir(&d).map_or(0, |r| r.flatten().filter(|e| skyloom_engine::image::is_image(&e.path())).count());
    if photos < 3 {
        return Err(Fail::bad(format!("At least 3 photos are needed; this has {photos}")));
    }
    app.db.queue_task(id, photos as i64, jobs::dir_size(&d) as i64)?;
    app.jobs.wake.notify_one();
    Ok(())
}

async fn upload(State(app): State<App>, Me(u): Me, P((p, t)): P<(i64, String)>, mut m: Multipart) -> Res<Json<Value>> {
    let t = find(&app, Some(&u), p, &t, true)?;
    if !t.partial {
        return Err(Fail::bad("This task is no longer accepting photos"));
    }
    let (_, n) = receive(&app, &t.id, &mut m).await?;
    if n == 0 {
        return Err(Fail::bad("No files were received"));
    }
    Ok(Json(json!({"success": true, "uploaded": n})))
}

async fn commit(State(app): State<App>, Me(u): Me, P((p, t)): P<(i64, String)>) -> Res<Json<Value>> {
    let t = find(&app, Some(&u), p, &t, true)?;
    if !t.partial {
        return Err(Fail::bad("This task has already started"));
    }
    start(&app, &t.id)?;
    Ok(Json(task_json(&app, &app.db.task(&t.id)?.ok_or_else(Fail::missing)?)))
}

async fn edit_task(State(app): State<App>, Me(u): Me, P((p, t)): P<(i64, String)>, a: Any) -> Res<Json<Value>> {
    let mut t = find(&app, Some(&u), p, &t, true)?;
    if let Some(n) = a.str("name").filter(|n| !n.is_empty()) {
        t.name = short(Some(n), 200);
    }
    if a.0.get("options").is_some() {
        t.options = clean_options(a.json("options"))?;
    }
    if let Some(v) = a.flag("public") {
        t.public = v;
    }
    if a.0.get("processing_node").is_some() && !matches!(t.status, Some(status::RUNNING)) {
        t.node_id = check_node(&app, a.int("processing_node"))?;
    }
    if let Some(to) = a.int("project").filter(|x| *x != p) {
        auth::project(&app, &u, to, true)?;
        t.project_id = to;
    }
    app.db.edit_task(&t)?;
    Ok(Json(task_json(&app, &app.db.task(&t.id)?.ok_or_else(Fail::missing)?)))
}

async fn cancel(State(app): State<App>, Me(u): Me, P((p, t)): P<(i64, String)>) -> Res<Json<Value>> {
    let t = find(&app, Some(&u), p, &t, true)?;
    let ok = jobs::cancel(&app, &t.id)?;
    Ok(Json(json!({"success": ok})))
}

async fn restart(State(app): State<App>, Me(u): Me, P((p, t)): P<(i64, String)>, a: Any) -> Res<Json<Value>> {
    let mut t = find(&app, Some(&u), p, &t, true)?;
    if matches!(t.status, Some(status::QUEUED | status::RUNNING)) {
        return Err(Fail::bad("This task is already running"));
    }
    if a.0.get("options").is_some() {
        t.options = clean_options(a.json("options"))?;
        app.db.edit_task(&t)?;
    }
    start(&app, &t.id).map_err(|e| if e.0 == 400 { Fail::bad("The original photos are not on this server, so this map cannot be processed again") } else { e })?;
    Ok(Json(json!({"success": true})))
}

async fn erase(app: &App, id: &str) -> Res<()> {
    jobs::cancel(app, id)?;
    app.db.delete_task(id)?;
    // Move away first: a stopping job may still be writing.
    let gone = app.data.join("trash").join(id);
    tokio::fs::create_dir_all(app.data.join("trash")).await?;
    if tokio::fs::rename(app.task_dir(id), &gone).await.is_ok() {
        tokio::spawn(async move { tokio::fs::remove_dir_all(gone).await });
    }
    Ok(())
}
async fn delete_task(State(app): State<App>, Me(u): Me, P((p, t)): P<(i64, String)>) -> Res<Json<Value>> {
    let t = find(&app, Some(&u), p, &t, true)?;
    erase(&app, &t.id).await?;
    Ok(Json(json!({"success": true})))
}

#[derive(Deserialize)]
struct Lines {
    line: Option<usize>,
    f: Option<String>,
}
async fn output(State(app): State<App>, Who(u): Who, P((p, t)): P<(i64, String)>, Query(q): Query<Lines>) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let s = tokio::fs::read(app.log_path(&t.id)).await.unwrap_or_default();
    let s = String::from_utf8_lossy(&s);
    let v: Vec<&str> = s.lines().skip(q.line.unwrap_or(0)).collect();
    if q.f.as_deref() == Some("json") {
        return Ok(Json(json!(v)).into_response());
    }
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], v.join("\n")).into_response())
}

// Importing results

async fn import(State(app): State<App>, Me(u): Me, P(p): P<i64>, mut m: Multipart) -> Res<Response> {
    auth::project(&app, &u, p, true)?;
    let id = uuid::Uuid::new_v4().to_string();
    let dir = app.task_dir(&id);
    tokio::fs::create_dir_all(&dir).await?;
    let zip = dir.join("import.zip");
    let (app2, id2) = (app.clone(), id.clone());
    let r = async move {
        let (mut name, mut got) = (String::new(), false);
        while let Some(mut f) = m.next_field().await.map_err(|e| Fail::bad(e.body_text()))? {
            if f.file_name().is_none() {
                if f.name() == Some("name") {
                    name = short(Some(text(f).await?), 200);
                }
                continue;
            }
            let mut w = tokio::io::BufWriter::with_capacity(1 << 18, tokio::fs::File::create(&zip).await?);
            while let Some(c) = f.chunk().await.map_err(|e| Fail::bad(e.body_text()))? {
                w.write_all(&c).await?;
            }
            w.flush().await?;
            got = true;
        }
        if !got {
            return Err(Fail::bad("Choose an all.zip file to import"));
        }
        let (z, d) = (zip.clone(), app2.assets_dir(&id2));
        heavy(move || jobs::unpack(&z, &d)).await?;
        tokio::fs::remove_file(&zip).await.ok();
        app2.db.add_task(&id2, p, if name.is_empty() { "Imported map" } else { &name }, &json!([]), None)?;
        let (a, i) = (app2.clone(), id2.clone());
        heavy(move || jobs::catalog(&a, &i)).await?;
        app2.db.end_task(&id2, status::COMPLETED, "")?;
        Ok(())
    }
    .await;
    if let Err(e) = r {
        app.db.delete_task(&id)?;
        tokio::fs::remove_dir_all(&dir).await.ok();
        return Err(e);
    }
    let t = app.db.task(&id)?.ok_or_else(Fail::missing)?;
    Ok((StatusCode::CREATED, Json(task_json(&app, &t))).into_response())
}

// Files

/// Serves a file with range support; `name` makes it a download.
async fn file(path: &Path, req: Request, name: Option<&str>) -> Res<Response> {
    let r = tower_http::services::ServeFile::new(path).oneshot(req).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    if r.status() == StatusCode::NOT_FOUND {
        return Err(Fail::missing());
    }
    let mut r = r.map(Body::new);
    if let Some(n) = name {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, disposition(n));
    }
    // User-supplied files must never run as pages of this site.
    r.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    Ok(r)
}

fn disposition(n: &str) -> HeaderValue {
    let safe: String = n.chars().map(|c| if c.is_ascii_alphanumeric() || "._- ".contains(c) { c } else { '_' }).collect();
    HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")).unwrap_or(HeaderValue::from_static("attachment"))
}

async fn download(State(app): State<App>, Who(u): Who, P((p, t, asset)): P<(i64, String, String)>, req: Request) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let dir = app.assets_dir(&t.id);
    if asset != "all.zip" {
        let a = jobs::ASSETS.iter().find(|a| a.0 == asset).ok_or_else(Fail::missing)?;
        return file(&dir.join(a.1), req, Some(&format!("{} - {asset}", t.name))).await;
    }
    if !dir.is_dir() {
        return Err(Fail::missing());
    }
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tokio::task::spawn_blocking(move || {
        if let Err(e) = zip_dir(&dir, Pipe(tx.clone(), Vec::with_capacity(1 << 18))) {
            // Break the connection rather than hand over a short file.
            let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
        }
    });
    let s = futures_util::stream::unfold(rx, |mut rx| async { rx.recv().await.map(|b| (b, rx)) });
    Ok((
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/zip")), (header::CONTENT_DISPOSITION, disposition(&format!("{} - all.zip", t.name)))],
        Body::from_stream(s),
    )
        .into_response())
}

struct Pipe(tokio::sync::mpsc::Sender<std::io::Result<bytes::Bytes>>, Vec<u8>);
impl std::io::Write for Pipe {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.1.extend_from_slice(b);
        if self.1.len() >= 1 << 18 {
            std::io::Write::flush(self)?;
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if !self.1.is_empty() {
            let b = std::mem::replace(&mut self.1, Vec::with_capacity(1 << 18));
            self.0.blocking_send(Ok(b.into())).map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        }
        Ok(())
    }
}

fn zip_dir(dir: &Path, out: Pipe) -> anyhow::Result<()> {
    let mut z = zip::ZipWriter::new_stream(out);
    let mut st = vec![dir.to_path_buf()];
    while let Some(d) = st.pop() {
        for e in std::fs::read_dir(&d)? {
            let p = e?.path();
            let rel = p.strip_prefix(dir)?.to_string_lossy().replace('\\', "/");
            if p.is_dir() {
                if rel != "viewer" {
                    st.push(p);
                }
                continue;
            }
            // Maps and clouds are compressed already.
            let packed = ["tif", "laz", "glb", "jpg", "png", "zip", "pdf"].iter().any(|x| rel.ends_with(x));
            let m = if packed { zip::CompressionMethod::Stored } else { zip::CompressionMethod::Deflated };
            let big = p.metadata()?.len() > 4_000_000_000;
            z.start_file(rel, zip::write::SimpleFileOptions::default().compression_method(m).large_file(big))?;
            std::io::copy(&mut std::io::BufReader::with_capacity(1 << 18, std::fs::File::open(&p)?), &mut z)?;
        }
    }
    let mut p = z.finish()?.into_inner();
    std::io::Write::flush(&mut p)?;
    Ok(())
}

async fn asset(State(app): State<App>, Who(u): Who, P((p, t, path)): P<(i64, String, String)>, req: Request) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let rel = Path::new(&path);
    if !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
        return Err(Fail::missing());
    }
    file(&app.assets_dir(&t.id).join(rel), req, None).await
}

async fn images(State(app): State<App>, Who(u): Who, P((p, t)): P<(i64, String)>) -> Res<Json<Value>> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let mut v: Vec<String> = std::fs::read_dir(app.images_dir(&t.id))
        .map(|r| r.flatten().filter(|e| skyloom_engine::image::is_image(&e.path())).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    v.sort();
    Ok(Json(json!(v)))
}

fn image_path(app: &App, t: &Task, name: &str) -> Res<PathBuf> {
    let n = file_name(name).filter(|n| n == name).ok_or_else(Fail::missing)?;
    Ok(app.images_dir(&t.id).join(n))
}

#[derive(Deserialize)]
struct Size {
    size: Option<usize>,
}

async fn image_thumb(State(app): State<App>, Who(u): Who, P((p, t, name)): P<(i64, String, String)>, Query(q): Query<Size>, req: Request) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let src = image_path(&app, &t, &name)?;
    if !src.is_file() {
        return Err(Fail::missing());
    }
    let size = if q.size.unwrap_or(320) > 480 { 1280 } else { 320 };
    let dst = app.task_dir(&t.id).join("thumbs").join(format!("{size}-{name}.jpg"));
    if !dst.is_file() {
        let d = dst.clone();
        heavy(move || {
            let im = skyloom_engine::image::decode(&src)?.fit(size);
            std::fs::create_dir_all(d.parent().unwrap())?;
            let tmp = d.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
            let mut o = vec![];
            jpeg_encoder::Encoder::new(&mut o, 82).encode(&im.px, im.w as u16, im.h as u16, jpeg_encoder::ColorType::Rgb)?;
            std::fs::write(&tmp, o)?;
            std::fs::rename(tmp, d)?;
            Ok(())
        })
        .await?;
    }
    file(&dst, req, None).await
}
async fn image_file(State(app): State<App>, Who(u): Who, P((p, t, name)): P<(i64, String, String)>, req: Request) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    file(&image_path(&app, &t, &name)?, req, Some(&name)).await
}

async fn thumbnail(State(app): State<App>, Who(u): Who, P((p, t)): P<(i64, String)>, Query(q): Query<Size>) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let d = app.assets_dir(&t.id);
    let src = ["odm_orthophoto/odm_orthophoto.tif", "odm_dem/dsm.tif"].iter().map(|n| d.join(n)).find(|p| p.is_file()).ok_or_else(Fail::missing)?;
    let size = q.size.unwrap_or(256).clamp(16, 1024);
    let (b, ty) = heavy(move || app.rasters.thumbnail(&src, size)).await?;
    Ok(([(header::CONTENT_TYPE, ty), (header::CACHE_CONTROL, "private, max-age=3600")], b).into_response())
}

async fn cloud(State(app): State<App>, Who(u): Who, P((p, t)): P<(i64, String)>, req: Request) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let d = app.assets_dir(&t.id);
    let bin = d.join("viewer/cloud.bin");
    if !bin.is_file() {
        let src = ["laz", "las"].iter().map(|e| d.join(format!("odm_georeferencing/odm_georeferenced_model.{e}"))).find(|p| p.is_file()).ok_or_else(Fail::missing)?;
        // One conversion at a time; others wait and then find the file.
        let _g = app.building.lock().await;
        if !bin.is_file() {
            let b = bin.clone();
            heavy(move || {
                let tmp = b.with_extension("tmp");
                skyloom_engine::output::viewer_cloud_from_las(&src, &tmp, 12_000_000)?;
                Ok(std::fs::rename(tmp, b)?)
            })
            .await?;
        }
    }
    file(&bin, req, None).await
}
async fn model(State(app): State<App>, Who(u): Who, P((p, t)): P<(i64, String)>, req: Request) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    file(&app.assets_dir(&t.id).join("odm_texturing/odm_textured_model_geo.glb"), req, None).await
}

// Map layers

fn layer_path(app: &App, t: &Task, layer: &str) -> Res<PathBuf> {
    let rel = match layer {
        "orthophoto" => "odm_orthophoto/odm_orthophoto.tif",
        "dsm" => "odm_dem/dsm.tif",
        "dtm" => "odm_dem/dtm.tif",
        _ => return Err(Fail::missing()),
    };
    let p = app.assets_dir(&t.id).join(rel);
    if p.is_file() { Ok(p) } else { Err(Fail::missing()) }
}

type Layer = P<(i64, String, String)>;

async fn tile_json(State(app): State<App>, Who(u): Who, P((p, t, l)): Layer, uri: Uri) -> Res<Json<Value>> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let f = layer_path(&app, &t, &l)?;
    let (b, (lo, hi)) = heavy(move || {
        let (_, t) = app.rasters.get(&f)?;
        Ok((crate::tiles::wgs_bounds(&t), crate::tiles::zooms(&t)))
    })
    .await?;
    let q = uri.query().map_or(String::new(), |q| format!("?{q}"));
    Ok(Json(json!({"tilejson": "2.1.0", "name": t.name, "version": "1.0.0", "scheme": "xyz", "bounds": b, "minzoom": lo, "maxzoom": hi,
        "tiles": [format!("/api/projects/{p}/tasks/{}/{l}/tiles/{{z}}/{{x}}/{{y}}{q}", t.id)]})))
}
async fn bounds(State(app): State<App>, Who(u): Who, P((p, t, l)): Layer) -> Res<Json<Value>> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let f = layer_path(&app, &t, &l)?;
    let b = heavy(move || Ok(crate::tiles::wgs_bounds(&*app.rasters.get(&f)?.1))).await?;
    Ok(Json(json!({"tile_type": l, "bounds": b})))
}
async fn metadata(State(app): State<App>, Who(u): Who, P((p, t, l)): Layer, Query(st): Query<Style>) -> Res<Json<Value>> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let f = layer_path(&app, &t, &l)?;
    let mut v = heavy(move || app.rasters.metadata(&f, &st)).await?;
    v["name"] = json!(t.name);
    Ok(Json(v))
}

/// One transparent pixel.
const EMPTY: &[u8] = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\0\0\0!\xf9\x04\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";

async fn tile(State(app): State<App>, Who(u): Who, P((p, t, l, z, x, y)): P<(i64, String, String, u32, u32, String)>, Query(mut st): Query<Style>) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let f = layer_path(&app, &t, &l)?;
    let y = y.split('.').next().unwrap_or("");
    let (y, s) = y.split_once('@').map_or((y, 1), |(y, s)| (y, s.trim_end_matches('x').parse::<usize>().unwrap_or(1).clamp(1, 4)));
    let y: u32 = y.parse().map_err(|_| Fail::missing())?;
    st.size = Some(st.size.unwrap_or(256) * s);
    match heavy(move || app.rasters.tile(&f, z, x, y, &st)).await? {
        Some((b, ty)) => Ok(([(header::CONTENT_TYPE, ty), (header::CACHE_CONTROL, "private, max-age=86400")], b).into_response()),
        // An empty tile rather than an error, which map libraries would log.
        None => Ok(([(header::CONTENT_TYPE, "image/gif"), (header::CACHE_CONTROL, "private, max-age=86400")], EMPTY).into_response()),
    }
}

async fn volume(State(app): State<App>, Who(u): Who, P((p, t)): P<(i64, String)>, a: Any) -> Res<Json<Value>> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let f = layer_path(&app, &t, &a.str("surface").unwrap_or("dsm".into()))?;
    let (area, base) = (a.json("area").unwrap_or(Value::Null), a.str("base").unwrap_or_default());
    Ok(Json(heavy(move || measure::volume(&*app.rasters.get(&f)?.1, &area, &base)).await?))
}
async fn profile(State(app): State<App>, Who(u): Who, P((p, t)): P<(i64, String)>, a: Any) -> Res<Json<Value>> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let fs: Vec<(&'static str, PathBuf)> = ["dsm", "dtm"].into_iter().filter_map(|l| Some((l, layer_path(&app, &t, l).ok()?))).collect();
    if fs.is_empty() {
        return Err(Fail::bad("This map has no elevation model"));
    }
    let line = a.json("line").unwrap_or(Value::Null);
    Ok(Json(
        heavy(move || {
            let open: Vec<_> = fs.iter().map(|(n, f)| Ok((*n, app.rasters.get(f)?.1))).collect::<anyhow::Result<_>>()?;
            measure::profile(&open.iter().map(|(n, t)| (*n, &**t)).collect::<Vec<_>>(), &line)
        })
        .await?,
    ))
}

#[derive(Deserialize)]
struct Contour {
    interval: Option<f64>,
    epsg: Option<u32>,
    download: Option<String>,
}
async fn contours(State(app): State<App>, Who(u): Who, P((p, t, l)): Layer, Query(q): Query<Contour>) -> Res<Response> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    if l == "orthophoto" {
        return Err(Fail::missing());
    }
    let f = layer_path(&app, &t, &l)?;
    let v = heavy(move || {
        let c = q.epsg.map(skyloom_geo::Crs::from_epsg).transpose()?;
        measure::contours(&*app.rasters.get(&f)?.1, q.interval.unwrap_or(1.0), c.as_ref())
    })
    .await?;
    let mut r = Json(v).into_response();
    if q.download.is_some() {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, disposition(&format!("{} - contours.geojson", t.name)));
    }
    Ok(r)
}

async fn export(State(app): State<App>, Who(u): Who, P((p, t, l)): Layer, a: Any) -> Res<Json<Value>> {
    let t = find(&app, u.as_ref(), p, &t, false)?;
    let src = layer_path(&app, &t, &l)?;
    let format = a.str("format").unwrap_or("gtiff".into());
    let ext = match format.as_str() {
        "gtiff" | "gtiff-rgb" => "tif",
        "jpg" | "png" => &format,
        _ => return Err(Fail::bad("The format must be gtiff, gtiff-rgb, jpg or png")),
    };
    let epsg = a.int("epsg").map(|e| u32::try_from(e).unwrap_or(0));
    if let Some(e) = epsg {
        skyloom_geo::Crs::from_epsg(e).map_err(|e| Fail::bad(e.to_string()))?;
    }
    let one = |k: &str| match &a.0[k] {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        v => Some(v.to_string()),
    };
    let st = Style { formula: one("formula"), color_map: one("color_map"), rescale: one("rescale"), hillshade: one("hillshade"), size: None };
    let id = uuid::Uuid::new_v4().to_string();
    let dir = app.data.join("exports");
    std::fs::create_dir_all(&dir)?;
    let dst = dir.join(format!("{id}.{ext}"));
    {
        let mut m = app.exports.lock().unwrap();
        let old = crate::db::now() - 3600;
        m.retain(|_, e| {
            let keep = e.at > old || e.state.is_none();
            if !keep {
                let _ = std::fs::remove_file(&e.file);
            }
            keep
        });
        if m.values().filter(|e| e.state.is_none()).count() >= 4 {
            return Err(Fail(429, "Several exports are already running. Try again in a moment.".into()));
        }
        let suffix = epsg.map_or(String::new(), |e| format!(" EPSG{e}"));
        m.insert(id.clone(), Export { user: u.map(|u| u.id), file: dst.clone(), name: format!("{} - {l}{suffix}.{ext}", t.name), state: None, at: crate::db::now() });
    }
    let i = id.clone();
    tokio::task::spawn_blocking(move || {
        let r = app.rasters.export(&src, &dst, &format, epsg, &st).map_err(|e| format!("{e:#}"));
        if r.is_err() {
            let _ = std::fs::remove_file(&dst);
        }
        if let Some(e) = app.exports.lock().unwrap().get_mut(&i) {
            e.state = Some(r);
        }
    });
    Ok(Json(json!({"celery_task_id": id})))
}
fn my_export(app: &App, u: &Option<User>, id: &str) -> Res<Export> {
    app.exports.lock().unwrap().get(id).filter(|e| e.user == u.as_ref().map(|u| u.id)).cloned().ok_or_else(Fail::missing)
}
async fn export_check(State(app): State<App>, Who(u): Who, P(id): P<String>) -> Res<Json<Value>> {
    Ok(Json(match my_export(&app, &u, &id)?.state {
        None => json!({"ready": false}),
        Some(Ok(())) => json!({"ready": true}),
        Some(Err(e)) => json!({"ready": true, "error": e}),
    }))
}
async fn export_get(State(app): State<App>, Who(u): Who, P(id): P<String>, req: Request) -> Res<Response> {
    let e = my_export(&app, &u, &id)?;
    file(&e.file, req, Some(&e.name)).await
}

// Processing nodes and presets

fn node_json(app: &App, n: &Node, u: &User) -> Value {
    let online = n.local || crate::db::now() - n.last_seen < 180;
    let mut v = json!({"id": n.id, "hostname": n.hostname, "port": n.port, "online": online, "local": n.local,
        "label": if n.label.is_empty() { format!("{}:{}", n.hostname, n.port) } else { n.label.clone() },
        "queue_count": if n.local { json!(app.db.load(n.id).unwrap_or(0)) } else { n.info["taskQueueCount"].clone() },
        "engine": if n.local { json!("skyloom") } else { n.info["engine"].clone() },
        "engine_version": if n.local { json!(env!("CARGO_PKG_VERSION")) } else { n.info["engineVersion"].clone() },
        "api_version": n.info["version"], "max_images": n.info["maxImages"],
        "available_options": if n.local { engine_opts::describe() } else { n.options.clone() }});
    if u.admin && !n.local {
        v["has_token"] = json!(!n.token.is_empty());
    }
    v
}
async fn nodes(State(app): State<App>, Me(u): Me) -> Res<Json<Value>> {
    Ok(Json(app.db.nodes()?.iter().map(|n| node_json(&app, n, &u)).collect()))
}
async fn one_node(State(app): State<App>, Me(u): Me, P(id): P<i64>) -> Res<Json<Value>> {
    let n = app.db.node(id)?.ok_or_else(Fail::missing)?;
    Ok(Json(node_json(&app, &n, &u)))
}
async fn all_options(Me(_): Me) -> Json<Value> {
    Json(engine_opts::describe())
}
async fn add_node(State(app): State<App>, Me(u): Me, a: Any) -> Res<Response> {
    auth::admin(&u)?;
    let host = a.str("hostname").unwrap_or_default();
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || ".-_[]:".contains(c)) {
        return Err(Fail::bad("Enter the host name or address only, for example 192.168.1.20"));
    }
    let port = a.int("port").unwrap_or(3000);
    if !(1..=65535).contains(&port) {
        return Err(Fail::bad("The port must be between 1 and 65535"));
    }
    let id = app.db.add_node(&host, port, &a.str("token").unwrap_or_default(), &short(a.str("label"), 100))?;
    let n = app.db.node(id)?.ok_or_else(Fail::missing)?;
    if let Err(e) = jobs::refresh_node(&app, &n).await {
        app.db.delete_node(id)?;
        return Err(Fail::bad(format!("Could not connect: {e:#}")));
    }
    let n = app.db.node(id)?.ok_or_else(Fail::missing)?;
    Ok((StatusCode::CREATED, Json(node_json(&app, &n, &u))).into_response())
}
async fn delete_node(State(app): State<App>, Me(u): Me, P(id): P<i64>) -> Res<StatusCode> {
    auth::admin(&u)?;
    if app.db.load(id)? > 0 {
        return Err(Fail::bad("This node has tasks running. Cancel them first."));
    }
    app.db.delete_node(id)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn presets(State(app): State<App>, Me(u): Me) -> Res<Json<Value>> {
    Ok(Json(json!(app.db.presets(&u)?)))
}
async fn add_preset(State(app): State<App>, Me(u): Me, a: Any) -> Res<Response> {
    let n = short(a.str("name"), 100);
    if n.is_empty() {
        return Err(Fail::bad("Give the preset a name"));
    }
    let id = app.db.add_preset(&u, &n, &clean_options(a.json("options"))?)?;
    Ok((StatusCode::CREATED, Json(json!({"id": id, "name": n}))).into_response())
}
async fn delete_preset(State(app): State<App>, Me(u): Me, P(id): P<i64>) -> Res<StatusCode> {
    if app.db.delete_preset(&u, id)? { Ok(StatusCode::NO_CONTENT) } else { Err(Fail::missing()) }
}
