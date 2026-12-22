//! SQLite storage. Queries take microseconds, so handlers call this directly.
use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
};

pub struct Db {
    c: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users(
  id INTEGER PRIMARY KEY, username TEXT NOT NULL UNIQUE COLLATE NOCASE, hash TEXT NOT NULL,
  admin INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sessions(
  token TEXT PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, expires INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS projects(
  id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
  owner INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS shares(
  project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  can_edit INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(project_id, user_id));
CREATE TABLE IF NOT EXISTS nodes(
  id INTEGER PRIMARY KEY AUTOINCREMENT, hostname TEXT NOT NULL, port INTEGER NOT NULL, token TEXT NOT NULL DEFAULT '',
  label TEXT NOT NULL DEFAULT '', local INTEGER NOT NULL DEFAULT 0, info TEXT NOT NULL DEFAULT '{}',
  options TEXT NOT NULL DEFAULT '[]', last_seen INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS presets(
  id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, options TEXT NOT NULL,
  owner INTEGER REFERENCES users(id) ON DELETE CASCADE, system INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS tasks(
  id TEXT PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  name TEXT NOT NULL DEFAULT '', status INTEGER, progress REAL NOT NULL DEFAULT 0, options TEXT NOT NULL DEFAULT '[]',
  node_id INTEGER REFERENCES nodes(id) ON DELETE SET NULL, remote TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL, queued INTEGER NOT NULL DEFAULT 0, started INTEGER, finished INTEGER,
  images INTEGER NOT NULL DEFAULT 0, size INTEGER NOT NULL DEFAULT 0, error TEXT NOT NULL DEFAULT '',
  public INTEGER NOT NULL DEFAULT 0, partial INTEGER NOT NULL DEFAULT 1, assets TEXT NOT NULL DEFAULT '[]',
  extent TEXT NOT NULL DEFAULT 'null', epsg INTEGER, stats TEXT NOT NULL DEFAULT '{}');
CREATE INDEX IF NOT EXISTS tasks_project ON tasks(project_id);
CREATE INDEX IF NOT EXISTS tasks_status ON tasks(status, queued);
";

pub mod status {
    pub const QUEUED: i64 = 10;
    pub const RUNNING: i64 = 20;
    pub const FAILED: i64 = 30;
    pub const COMPLETED: i64 = 40;
    pub const CANCELED: i64 = 50;
}

#[derive(Clone, Debug, Serialize)]
pub struct User {
    pub id: i64,
    pub username: String,
    #[serde(rename = "is_superuser")]
    pub admin: bool,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub owner: i64,
    pub created_at: String,
}

#[derive(Clone, Debug)]
pub struct Task {
    pub id: String,
    pub project_id: i64,
    pub name: String,
    pub status: Option<i64>,
    pub progress: f64,
    pub options: Value,
    pub node_id: Option<i64>,
    pub remote: String,
    pub created_at: String,
    pub started: Option<i64>,
    pub finished: Option<i64>,
    pub images: i64,
    pub size: i64,
    pub error: String,
    pub public: bool,
    pub partial: bool,
    pub assets: Value,
    pub extent: Value,
    pub epsg: Option<i64>,
    pub stats: Value,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub id: i64,
    pub hostname: String,
    pub port: i64,
    pub token: String,
    pub label: String,
    pub local: bool,
    pub info: Value,
    pub options: Value,
    pub last_seen: i64,
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
pub fn stamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn js(r: &Row, i: &str) -> rusqlite::Result<Value> {
    Ok(serde_json::from_str(&r.get::<_, String>(i)?).unwrap_or(Value::Null))
}

impl Task {
    fn row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            project_id: r.get("project_id")?,
            name: r.get("name")?,
            status: r.get("status")?,
            progress: r.get("progress")?,
            options: js(r, "options")?,
            node_id: r.get("node_id")?,
            remote: r.get("remote")?,
            created_at: r.get("created_at")?,
            started: r.get("started")?,
            finished: r.get("finished")?,
            images: r.get("images")?,
            size: r.get("size")?,
            error: r.get("error")?,
            public: r.get("public")?,
            partial: r.get("partial")?,
            assets: js(r, "assets")?,
            extent: js(r, "extent")?,
            epsg: r.get("epsg")?,
            stats: js(r, "stats")?,
        })
    }
}

impl Node {
    fn row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            hostname: r.get("hostname")?,
            port: r.get("port")?,
            token: r.get("token")?,
            label: r.get("label")?,
            local: r.get("local")?,
            info: js(r, "info")?,
            options: js(r, "options")?,
            last_seen: r.get("last_seen")?,
        })
    }
}

fn project(r: &Row) -> rusqlite::Result<Project> {
    Ok(Project { id: r.get("id")?, name: r.get("name")?, description: r.get("description")?, owner: r.get("owner")?, created_at: r.get("created_at")? })
}

fn user(r: &Row) -> rusqlite::Result<User> {
    Ok(User { id: r.get("id")?, username: r.get("username")?, admin: r.get("admin")? })
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let c = Connection::open(path)?;
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        c.execute_batch(SCHEMA)?;
        let d = Self { c: Mutex::new(c) };
        d.seed()?;
        Ok(d)
    }

    fn seed(&self) -> Result<()> {
        let c = self.lock();
        if !c.query_row("SELECT EXISTS(SELECT 1 FROM nodes WHERE local=1)", [], |r| r.get::<_, bool>(0))? {
            c.execute("INSERT INTO nodes(hostname, port, label, local) VALUES('local', 0, 'Built-in engine', 1)", [])?;
        }
        if !c.query_row("SELECT EXISTS(SELECT 1 FROM presets WHERE system=1)", [], |r| r.get::<_, bool>(0))? {
            for (name, o) in [
                ("Balanced", json!([])),
                ("Quick look", json!([{"name": "quality", "value": "fast"}, {"name": "orthophoto-resolution", "value": 10}])),
                ("High detail", json!([{"name": "quality", "value": "high"}, {"name": "orthophoto-resolution", "value": 1}, {"name": "dem-resolution", "value": 2}])),
            ] {
                c.execute("INSERT INTO presets(name, options, system, created_at) VALUES(?,?,1,?)", params![name, o.to_string(), stamp()])?;
            }
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.c.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Users and sessions

    pub fn user_count(&self) -> Result<i64> {
        Ok(self.lock().query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?)
    }
    /// Creates the first administrator; fails if any user exists.
    pub fn first_user(&self, name: &str, hash: &str) -> Result<bool> {
        let n = self.lock().execute(
            "INSERT INTO users(username, hash, admin, created_at) SELECT ?, ?, 1, ? WHERE NOT EXISTS(SELECT 1 FROM users)",
            params![name, hash, stamp()],
        )?;
        Ok(n == 1)
    }
    pub fn add_user(&self, name: &str, hash: &str, admin: bool) -> Result<i64> {
        let c = self.lock();
        if c.query_row("SELECT EXISTS(SELECT 1 FROM users WHERE username=?)", [name], |r| r.get::<_, bool>(0))? {
            bail!("A user with that name already exists");
        }
        c.execute("INSERT INTO users(username, hash, admin, created_at) VALUES(?,?,?,?)", params![name, hash, admin, stamp()])?;
        Ok(c.last_insert_rowid())
    }
    pub fn users(&self) -> Result<Vec<User>> {
        Ok(self.lock().prepare("SELECT * FROM users ORDER BY username")?.query_map([], user)?.collect::<Result<_, _>>()?)
    }
    pub fn user(&self, id: i64) -> Result<Option<User>> {
        Ok(self.lock().query_row("SELECT * FROM users WHERE id=?", [id], user).optional()?)
    }
    pub fn login(&self, name: &str) -> Result<Option<(User, String)>> {
        Ok(self.lock().query_row("SELECT * FROM users WHERE username=?", [name], |r| Ok((user(r)?, r.get("hash")?))).optional()?)
    }
    pub fn set_password(&self, id: i64, hash: &str) -> Result<()> {
        let c = self.lock();
        c.execute("UPDATE users SET hash=? WHERE id=?", params![hash, id])?;
        c.execute("DELETE FROM sessions WHERE user_id=?", [id])?;
        Ok(())
    }
    pub fn set_admin(&self, id: i64, admin: bool) -> Result<()> {
        self.lock().execute("UPDATE users SET admin=? WHERE id=?", params![admin, id])?;
        Ok(())
    }
    pub fn admins(&self) -> Result<i64> {
        Ok(self.lock().query_row("SELECT COUNT(*) FROM users WHERE admin=1", [], |r| r.get(0))?)
    }
    pub fn delete_user(&self, id: i64) -> Result<()> {
        self.lock().execute("DELETE FROM users WHERE id=?", [id])?;
        Ok(())
    }
    pub fn add_session(&self, token_hash: &str, user: i64, expires: i64) -> Result<()> {
        let c = self.lock();
        c.execute("DELETE FROM sessions WHERE expires<?", [now()])?;
        c.execute("INSERT INTO sessions(token, user_id, expires) VALUES(?,?,?)", params![token_hash, user, expires])?;
        Ok(())
    }
    pub fn session(&self, token_hash: &str) -> Result<Option<User>> {
        Ok(self
            .lock()
            .prepare_cached("SELECT u.* FROM sessions s JOIN users u ON u.id=s.user_id WHERE s.token=? AND s.expires>?")?
            .query_row(params![token_hash, now()], user)
            .optional()?)
    }
    pub fn end_session(&self, token_hash: &str) -> Result<()> {
        self.lock().execute("DELETE FROM sessions WHERE token=?", [token_hash])?;
        Ok(())
    }

    // Projects

    pub fn projects(&self, u: &User) -> Result<Vec<Project>> {
        Ok(self
            .lock()
            .prepare("SELECT * FROM projects p WHERE ?1 OR owner=?2 OR EXISTS(SELECT 1 FROM shares WHERE project_id=p.id AND user_id=?2) ORDER BY id DESC")?
            .query_map(params![u.admin, u.id], project)?
            .collect::<Result<_, _>>()?)
    }
    pub fn project(&self, id: i64) -> Result<Option<Project>> {
        Ok(self.lock().query_row("SELECT * FROM projects WHERE id=?", [id], project).optional()?)
    }
    pub fn add_project(&self, name: &str, desc: &str, owner: i64) -> Result<i64> {
        let c = self.lock();
        c.execute("INSERT INTO projects(name, description, owner, created_at) VALUES(?,?,?,?)", params![name, desc, owner, stamp()])?;
        Ok(c.last_insert_rowid())
    }
    pub fn edit_project(&self, id: i64, name: &str, desc: &str) -> Result<()> {
        self.lock().execute("UPDATE projects SET name=?, description=? WHERE id=?", params![name, desc, id])?;
        Ok(())
    }
    pub fn delete_project(&self, id: i64) -> Result<()> {
        self.lock().execute("DELETE FROM projects WHERE id=?", [id])?;
        Ok(())
    }
    /// None: no access. Some(true): may edit.
    pub fn access(&self, u: &User, p: &Project) -> Result<Option<bool>> {
        if u.admin || p.owner == u.id {
            return Ok(Some(true));
        }
        Ok(self
            .lock()
            .query_row("SELECT can_edit FROM shares WHERE project_id=? AND user_id=?", params![p.id, u.id], |r| r.get(0))
            .optional()?)
    }
    pub fn shares(&self, id: i64) -> Result<Vec<(i64, String, bool)>> {
        Ok(self
            .lock()
            .prepare("SELECT u.id, u.username, s.can_edit FROM shares s JOIN users u ON u.id=s.user_id WHERE s.project_id=? ORDER BY u.username")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?)
    }
    pub fn set_share(&self, project: i64, user: i64, edit: Option<bool>) -> Result<()> {
        let c = self.lock();
        match edit {
            Some(e) => c.execute("INSERT INTO shares VALUES(?1,?2,?3) ON CONFLICT DO UPDATE SET can_edit=?3", params![project, user, e])?,
            None => c.execute("DELETE FROM shares WHERE project_id=? AND user_id=?", params![project, user])?,
        };
        Ok(())
    }

    // Tasks

    pub fn tasks(&self, project: i64) -> Result<Vec<Task>> {
        Ok(self
            .lock()
            .prepare("SELECT * FROM tasks WHERE project_id=? ORDER BY created_at DESC")?
            .query_map([project], Task::row)?
            .collect::<Result<_, _>>()?)
    }
    pub fn task(&self, id: &str) -> Result<Option<Task>> {
        Ok(self.lock().prepare_cached("SELECT * FROM tasks WHERE id=?")?.query_row([id], Task::row).optional()?)
    }
    pub fn add_task(&self, id: &str, project: i64, name: &str, options: &Value, node: Option<i64>) -> Result<()> {
        self.lock().execute(
            "INSERT INTO tasks(id, project_id, name, options, node_id, created_at) VALUES(?,?,?,?,?,?)",
            params![id, project, name, options.to_string(), node, stamp()],
        )?;
        Ok(())
    }
    pub fn edit_task(&self, t: &Task) -> Result<()> {
        self.lock().execute(
            "UPDATE tasks SET name=?, options=?, node_id=?, public=?, project_id=? WHERE id=?",
            params![t.name, t.options.to_string(), t.node_id, t.public, t.project_id, t.id],
        )?;
        Ok(())
    }
    pub fn delete_task(&self, id: &str) -> Result<()> {
        self.lock().execute("DELETE FROM tasks WHERE id=?", [id])?;
        Ok(())
    }
    pub fn queue_task(&self, id: &str, images: i64, size: i64) -> Result<()> {
        self.lock().execute(
            "UPDATE tasks SET status=?, partial=0, progress=0, error='', remote='', queued=?, started=NULL, finished=NULL, images=?, size=? WHERE id=?",
            params![status::QUEUED, chrono::Utc::now().timestamp_millis(), images, size, id],
        )?;
        Ok(())
    }
    pub fn queued(&self) -> Result<Vec<Task>> {
        Ok(self
            .lock()
            .prepare("SELECT * FROM tasks WHERE status=? ORDER BY queued")?
            .query_map([status::QUEUED], Task::row)?
            .collect::<Result<_, _>>()?)
    }
    /// Moves a queued task to running. False if it was changed meanwhile.
    pub fn claim(&self, id: &str, node: i64) -> Result<bool> {
        Ok(self.lock().execute(
            "UPDATE tasks SET status=?, node_id=?, started=?, progress=0 WHERE id=? AND status=?",
            params![status::RUNNING, node, now(), id, status::QUEUED],
        )? == 1)
    }
    pub fn progress(&self, id: &str, p: f64) -> Result<()> {
        self.lock().execute("UPDATE tasks SET progress=? WHERE id=? AND status=?", params![p, id, status::RUNNING])?;
        Ok(())
    }
    pub fn set_remote(&self, id: &str, uuid: &str) -> Result<()> {
        self.lock().execute("UPDATE tasks SET remote=? WHERE id=?", params![uuid, id])?;
        Ok(())
    }
    /// Ends a task that is still active. False if it had already ended.
    pub fn end_task(&self, id: &str, st: i64, error: &str) -> Result<bool> {
        Ok(self.lock().execute(
            "UPDATE tasks SET status=?, error=?, finished=?, partial=0, progress=CASE WHEN ?1=40 THEN 1 ELSE progress END WHERE id=? AND (status IS NULL OR status IN (10,20))",
            params![st, error, now(), id],
        )? == 1)
    }
    pub fn set_results(&self, id: &str, assets: &Value, extent: &Value, epsg: Option<u32>, stats: &Value, size: i64) -> Result<()> {
        self.lock().execute(
            "UPDATE tasks SET assets=?, extent=?, epsg=?, stats=?, size=? WHERE id=?",
            params![assets.to_string(), extent.to_string(), epsg, stats.to_string(), size, id],
        )?;
        Ok(())
    }
    /// After a restart: local work starts over, remote work is picked up again.
    pub fn recover(&self) -> Result<Vec<Task>> {
        let c = self.lock();
        c.execute(
            "UPDATE tasks SET status=10 WHERE status=20 AND (remote='' OR node_id IS NULL OR node_id IN (SELECT id FROM nodes WHERE local=1))",
            [],
        )?;
        let v = c.prepare("SELECT * FROM tasks WHERE status=20")?.query_map([], Task::row)?.collect::<Result<_, _>>()?;
        Ok(v)
    }
    pub fn load(&self, node: i64) -> Result<i64> {
        Ok(self.lock().query_row("SELECT COUNT(*) FROM tasks WHERE node_id=? AND status IN (10,20)", [node], |r| r.get(0))?)
    }

    // Processing nodes

    pub fn nodes(&self) -> Result<Vec<Node>> {
        Ok(self.lock().prepare("SELECT * FROM nodes ORDER BY local DESC, id")?.query_map([], Node::row)?.collect::<Result<_, _>>()?)
    }
    pub fn node(&self, id: i64) -> Result<Option<Node>> {
        Ok(self.lock().query_row("SELECT * FROM nodes WHERE id=?", [id], Node::row).optional()?)
    }
    pub fn add_node(&self, host: &str, port: i64, token: &str, label: &str) -> Result<i64> {
        let c = self.lock();
        c.execute("INSERT INTO nodes(hostname, port, token, label) VALUES(?,?,?,?)", params![host, port, token, label])?;
        Ok(c.last_insert_rowid())
    }
    pub fn seen_node(&self, id: i64, info: &Value, options: &Value) -> Result<()> {
        self.lock().execute("UPDATE nodes SET info=?, options=?, last_seen=? WHERE id=?", params![info.to_string(), options.to_string(), now(), id])?;
        Ok(())
    }
    pub fn delete_node(&self, id: i64) -> Result<()> {
        self.lock().execute("DELETE FROM nodes WHERE id=? AND local=0", [id])?;
        Ok(())
    }

    // Presets

    pub fn presets(&self, u: &User) -> Result<Vec<Value>> {
        Ok(self
            .lock()
            .prepare("SELECT * FROM presets WHERE system=1 OR owner=? ORDER BY system DESC, id")?
            .query_map([u.id], |r| {
                Ok(json!({"id": r.get::<_, i64>("id")?, "name": r.get::<_, String>("name")?, "options": js(r, "options")?,
                    "system": r.get::<_, bool>("system")?, "created_at": r.get::<_, String>("created_at")?, "owner": r.get::<_, Option<i64>>("owner")?}))
            })?
            .collect::<Result<_, _>>()?)
    }
    pub fn add_preset(&self, u: &User, name: &str, options: &Value) -> Result<i64> {
        let c = self.lock();
        c.execute("INSERT INTO presets(name, options, owner, created_at) VALUES(?,?,?,?)", params![name, options.to_string(), u.id, stamp()])?;
        Ok(c.last_insert_rowid())
    }
    pub fn delete_preset(&self, u: &User, id: i64) -> Result<bool> {
        Ok(self.lock().execute("DELETE FROM presets WHERE id=? AND owner=? AND system=0", params![id, u.id])? == 1)
    }
}
