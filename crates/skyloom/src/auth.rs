//! Passwords, sessions and access checks.
use crate::{
    db::{now, Project, Task, User},
    web::{App, Fail, Res},
};
use argon2::{
    password_hash::{PasswordHasher, PasswordVerifier},
    Argon2, PasswordHash,
};
use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts, HeaderMap, Method},
};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Mutex};

pub const COOKIE: &str = "skyloom_session";
const WEEK: i64 = 7 * 86400;

pub fn hash(pw: &str) -> anyhow::Result<String> {
    Ok(Argon2::default().hash_password(pw.as_bytes()).map_err(|e| anyhow::anyhow!("{e}"))?.to_string())
}

pub fn verify(pw: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
}

pub fn check_new(name: &str, pw: &str) -> Res<()> {
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_alphanumeric() || "@._+-".contains(c)) {
        return Err(Fail::bad("Use letters, numbers and @ . _ + - in the user name"));
    }
    if pw.chars().count() < 8 {
        return Err(Fail::bad("The password needs at least 8 characters"));
    }
    Ok(())
}

pub fn digest(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn new_token() -> String {
    let b: [u8; 32] = rand::random();
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Slows down password guessing, per user name.
#[derive(Default)]
pub struct Throttle(Mutex<HashMap<String, (u32, i64)>>);
impl Throttle {
    pub fn check(&self, name: &str) -> Res<()> {
        let m = self.0.lock().unwrap();
        match m.get(&name.to_lowercase()) {
            Some((n, t)) if *n >= 8 && now() - t < 60 => Err(Fail(429, "Too many attempts. Wait a minute and try again.".into())),
            _ => Ok(()),
        }
    }
    pub fn result(&self, name: &str, ok: bool) {
        let mut m = self.0.lock().unwrap();
        if ok {
            m.remove(&name.to_lowercase());
            return;
        }
        if m.len() > 10_000 {
            m.retain(|_, v| now() - v.1 < 60);
        }
        let e = m.entry(name.to_lowercase()).or_insert((0, 0));
        if now() - e.1 > 60 {
            e.0 = 0;
        }
        *e = (e.0 + 1, now());
    }
}

/// Checks credentials and opens a session; returns its token.
pub async fn sign_in(app: &App, name: &str, pw: &str) -> Res<(User, String)> {
    app.throttle.check(name)?;
    let found = app.db.login(name)?;
    let pw = pw.to_string();
    // Hash even for unknown names so that timing does not reveal them.
    let stored = found.as_ref().map_or_else(|| app.dummy_hash.clone(), |f| f.1.clone());
    let ok = tokio::task::spawn_blocking(move || verify(&pw, &stored)).await?;
    app.throttle.result(name, ok && found.is_some());
    match found {
        Some((u, _)) if ok => {
            let t = open_session(app, &u)?;
            Ok((u, t))
        }
        _ => Err(Fail(400, "Wrong user name or password".into())),
    }
}

pub fn open_session(app: &App, u: &User) -> Res<String> {
    let t = new_token();
    app.db.add_session(&digest(&t), u.id, now() + 4 * WEEK)?;
    Ok(t)
}

pub fn cookie(token: &str, headers: &HeaderMap) -> String {
    let https = headers.get("x-forwarded-proto").is_some_and(|v| v == "https");
    let age = if token.is_empty() { 0 } else { 4 * WEEK };
    format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{}", if https { "; Secure" } else { "" })
}

pub fn cookie_token(h: &HeaderMap) -> Option<String> {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('=').map(str::to_string))
}

/// Who is asking; `None` for anonymous visitors.
pub struct Who(pub Option<User>);
/// A signed-in user, or 401.
pub struct Me(pub User);

fn identify(p: &Parts, app: &App) -> Res<Option<User>> {
    let bearer = p.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| {
        let (k, t) = v.split_once(' ')?;
        ["jwt", "bearer", "token"].contains(&k.to_ascii_lowercase().as_str()).then(|| t.trim().to_string())
    });
    if let Some(t) = bearer {
        return app.db.session(&digest(&t))?.map(Some).ok_or(Fail(401, "The token is not valid or has expired".into()));
    }
    let Some(t) = cookie_token(&p.headers) else { return Ok(None) };
    // Cookies are sent by the browser on its own, so changes must come from our pages.
    if !matches!(p.method, Method::GET | Method::HEAD | Method::OPTIONS) && !same_origin(&p.headers) {
        return Err(Fail(403, "Cross-site request refused".into()));
    }
    Ok(app.db.session(&digest(&t))?)
}

fn same_origin(h: &HeaderMap) -> bool {
    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    if let Some(s) = get("sec-fetch-site") {
        return s == "same-origin" || s == "none";
    }
    match get("origin") {
        Some(o) => o.split_once("://").map(|x| x.1) == get("x-forwarded-host").or(get("host")),
        None => true, // not a browser
    }
}

impl FromRequestParts<App> for Who {
    type Rejection = Fail;
    async fn from_request_parts(p: &mut Parts, app: &App) -> Result<Self, Fail> {
        identify(p, app).map(Who)
    }
}
impl FromRequestParts<App> for Me {
    type Rejection = Fail;
    async fn from_request_parts(p: &mut Parts, app: &App) -> Result<Self, Fail> {
        identify(p, app)?.map(Me).ok_or(Fail(401, "Sign in first".into()))
    }
}

pub fn admin(u: &User) -> Res<()> {
    if u.admin { Ok(()) } else { Err(Fail(403, "Only administrators can do this".into())) }
}

/// The project, if `u` may see it (and edit it, if `edit`).
pub fn project(app: &App, u: &User, id: i64, edit: bool) -> Res<Project> {
    let p = app.db.project(id)?.ok_or_else(Fail::missing)?;
    match app.db.access(u, &p)? {
        Some(e) if e || !edit => Ok(p),
        Some(_) => Err(Fail(403, "You can view this project but not change it".into())),
        None => Err(Fail::missing()),
    }
}

pub fn task(app: &App, who: Option<&User>, pid: i64, id: &str, edit: bool) -> Res<Task> {
    let t = app.db.task(id)?.filter(|t| t.project_id == pid).ok_or_else(Fail::missing)?;
    if t.public && !edit {
        return Ok(t);
    }
    // Do not reveal which private tasks exist.
    project(app, who.ok_or_else(Fail::missing)?, pid, edit)?;
    Ok(t)
}
