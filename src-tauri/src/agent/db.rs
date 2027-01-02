// Jobs, their steps, what the user allowed, and the files as they were. One file, sealed like the synced copy (store.rs).
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::Value;

use super::folder::Before;
use crate::crypto::Key;

const SCHEMA: &str = "PRAGMA foreign_keys = ON;
  CREATE TABLE IF NOT EXISTS jobs (id TEXT PRIMARY KEY, goal TEXT NOT NULL, state TEXT NOT NULL, folders TEXT NOT NULL, memo TEXT NOT NULL DEFAULT '',
    sources TEXT NOT NULL DEFAULT '[]', changed INTEGER NOT NULL DEFAULT 0, max_steps INTEGER NOT NULL, answer TEXT NOT NULL DEFAULT '', plan TEXT, created INTEGER NOT NULL, updated INTEGER NOT NULL,
    chat TEXT, told INTEGER);
  CREATE TABLE IF NOT EXISTS steps (id INTEGER PRIMARY KEY AUTOINCREMENT, job TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE, action TEXT NOT NULL, args TEXT NOT NULL,
    label TEXT NOT NULL, state TEXT NOT NULL, why TEXT NOT NULL DEFAULT '', scope TEXT, result TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL);
  CREATE INDEX IF NOT EXISTS steps_by_job ON steps (job, id);
  CREATE TABLE IF NOT EXISTS kept (id INTEGER PRIMARY KEY AUTOINCREMENT, step INTEGER NOT NULL REFERENCES steps(id) ON DELETE CASCADE, path TEXT NOT NULL, before BLOB, after TEXT);
  CREATE TABLE IF NOT EXISTS grants (scope TEXT PRIMARY KEY, at INTEGER NOT NULL);
  CREATE TABLE IF NOT EXISTS closed (name TEXT PRIMARY KEY);
  CREATE TABLE IF NOT EXISTS plans (id TEXT PRIMARY KEY, body TEXT NOT NULL, next INTEGER, on_ INTEGER NOT NULL DEFAULT 1);";

// waiting: on the list. asking: a step needs a yes. paused: the app closed in the middle. The last three are over.
pub const OVER: [&str; 3] = ["done", "failed", "stopped"];

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub goal: String,
    pub state: String,
    pub folders: Vec<PathBuf>,
    // What the work loop needs to go on after a restart; its own format (src/agent/job.ts).
    pub memo: String,
    // Where text from outside came from: "site:<host>", "app:<program>", "mcp:<server>", "github".
    pub sources: Vec<String>,
    pub changed: bool,
    pub max_steps: i64,
    pub answer: String,
    pub plan: Option<String>,
    pub created: i64,
    pub updated: i64,
    pub chat: Option<String>,
    pub told: Option<i64>,
}

// waiting: asked, not run. started: running, or cut off by a restart (unknown). refused: the user said no.
#[derive(Serialize, Clone, Debug)]
pub struct Step {
    pub id: i64,
    pub job: String,
    pub action: String,
    pub args: Value,
    pub label: String,
    pub state: String,
    pub why: String,
    pub scope: Option<String>,
    pub result: String,
    pub at: i64,
    pub undo: bool,
}

pub struct Db(Connection);
type R<T> = Result<T, String>;
fn no(e: rusqlite::Error) -> String {
    format!("The computer could not save that job: {e}")
}

fn job(r: &Row) -> rusqlite::Result<Job> {
    Ok(Job { id: r.get(0)?, goal: r.get(1)?, state: r.get(2)?, folders: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(), memo: r.get(4)?, sources: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(), changed: r.get(6)?, max_steps: r.get(7)?, answer: r.get(8)?, plan: r.get(9)?, created: r.get(10)?, updated: r.get(11)?, chat: r.get(12)?, told: r.get(13)? })
}
const JOB: &str = "SELECT id, goal, state, folders, memo, sources, changed, max_steps, answer, plan, created, updated, chat, told FROM jobs";
fn step(r: &Row) -> rusqlite::Result<Step> {
    Ok(Step { id: r.get(0)?, job: r.get(1)?, action: r.get(2)?, args: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(), label: r.get(4)?, state: r.get(5)?, why: r.get(6)?, scope: r.get(7)?, result: r.get(8)?, at: r.get(9)?, undo: r.get(10)? })
}
const STEP: &str = "SELECT id, job, action, args, label, state, why, scope, result, at, state = 'done' AND EXISTS (SELECT 1 FROM kept WHERE step = steps.id) FROM steps";

impl Db {
    pub fn open(path: &Path, key: &Key) -> R<Db> {
        let c = crate::store::keyed(path, key).map_err(no)?;
        c.execute_batch(SCHEMA).map_err(no)?;
        let db = Db(c);
        if db.0.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).map_err(no)? == 0 {
            db.fresh()?;
        }
        db.after_restart()?;
        Ok(db)
    }

    // A step that had started may or may not have happened, so it is never run again by itself.
    pub fn after_restart(&self) -> R<()> {
        self.0
            .execute_batch(
                "UPDATE steps SET state = 'unknown', result = 'Monk AI closed while this step ran, so nobody knows whether it happened.' WHERE state = 'started';
                 UPDATE jobs SET state = 'paused' WHERE state = 'working';",
            )
            .map_err(no)
    }

    pub fn add(&self, id: &str, goal: &str, folders: &[PathBuf], max_steps: i64, plan: Option<&str>, now: i64) -> R<Job> {
        self.0
            .execute("INSERT INTO jobs (id, goal, state, folders, max_steps, plan, created, updated) VALUES (?, ?, 'waiting', ?, ?, ?, ?, ?)", params![id, goal, serde_json::to_string(folders).unwrap_or_default(), max_steps, plan, now, now])
            .map_err(no)?;
        self.job(id)
    }
    pub fn job(&self, id: &str) -> R<Job> {
        self.0.query_row(&format!("{JOB} WHERE id = ?"), [id], job).optional().map_err(no)?.ok_or_else(|| "That job is gone.".into())
    }
    pub fn jobs(&self) -> R<Vec<Job>> {
        let mut q = self.0.prepare(&format!("{JOB} ORDER BY created DESC LIMIT 200")).map_err(no)?;
        q.query_map([], job).and_then(|r| r.collect()).map_err(no)
    }
    pub fn steps(&self, id: &str) -> R<Vec<Step>> {
        let mut q = self.0.prepare(&format!("{STEP} WHERE job = ? ORDER BY id")).map_err(no)?;
        q.query_map([id], step).and_then(|r| r.collect()).map_err(no)
    }
    pub fn step(&self, id: i64) -> R<Step> {
        self.0.query_row(&format!("{STEP} WHERE id = ?"), [id], step).optional().map_err(no)?.ok_or_else(|| "That step is gone.".into())
    }

    // A job that is over stays over. Returns false when nothing changed.
    pub fn set_state(&self, id: &str, state: &str, now: i64) -> R<bool> {
        self.0.execute("UPDATE jobs SET state = ?, updated = ? WHERE id = ? AND state NOT IN ('done', 'failed', 'stopped')", params![state, now, id]).map(|n| n > 0).map_err(no)
    }
    pub fn finish(&self, id: &str, state: &str, answer: &str, now: i64) -> R<bool> {
        let done = self.set_state(id, state, now)?;
        if done {
            self.0.execute("UPDATE jobs SET answer = ? WHERE id = ?", params![answer, id]).map_err(no)?;
            self.0.execute("UPDATE steps SET state = 'refused' WHERE job = ? AND state = 'waiting'", [id]).map_err(no)?;
        }
        Ok(done)
    }
    // The chat a job was asked in, and later the time of the reply that says how it went.
    pub fn in_chat(&self, id: &str, chat: &str) -> R<()> {
        self.0.execute("UPDATE jobs SET chat = ? WHERE id = ?", params![chat, id]).map(|_| ()).map_err(no)
    }
    pub fn told(&self, id: &str, at: i64) -> R<()> {
        self.0.execute("UPDATE jobs SET told = ? WHERE id = ?", params![at, id]).map(|_| ()).map_err(no)
    }
    pub fn folders(&self, id: &str, folders: &[PathBuf]) -> R<()> {
        self.0.execute("UPDATE jobs SET folders = ? WHERE id = ?", params![serde_json::to_string(folders).unwrap_or_default(), id]).map(|_| ()).map_err(no)
    }
    pub fn memo(&self, id: &str, memo: &str) -> R<()> {
        self.0.execute("UPDATE jobs SET memo = ? WHERE id = ?", params![memo, id]).map(|_| ()).map_err(no)
    }
    // Only ever added to.
    pub fn mark(&self, id: &str, source: Option<&str>, changed: bool) -> R<()> {
        let mut all = self.job(id)?.sources;
        if let Some(s) = source.filter(|s| !all.iter().any(|a| a == s)) {
            all.push(s.into());
        }
        self.0.execute("UPDATE jobs SET sources = ?, changed = changed OR ? WHERE id = ?", params![serde_json::json!(all).to_string(), changed, id]).map(|_| ()).map_err(no)
    }
    // Jobs in chats and from a paired phone are on at first (owner, 2027-01-01). Turned off once, they stay off.
    fn fresh(&self) -> R<()> {
        self.0.execute_batch(&format!("INSERT OR IGNORE INTO grants (scope, at) VALUES ('{}', 0), ('{}', 0); PRAGMA user_version = 1;", super::CHATS, super::PHONE)).map_err(no)
    }
    // Delete everything. all: also what the user allowed and closed on this computer, back to how it was at first.
    pub fn wipe(&self, all: bool) -> R<()> {
        self.0.execute_batch("DELETE FROM jobs; DELETE FROM plans;").map_err(no)?;
        if all {
            self.0.execute_batch("DELETE FROM grants; DELETE FROM closed;").map_err(no)?;
            self.fresh()?;
        }
        self.0.execute_batch("VACUUM").map_err(no)
    }
    pub fn forget(&self, id: &str) -> R<()> {
        self.0.execute("DELETE FROM jobs WHERE id = ? AND state IN ('done', 'failed', 'stopped')", [id]).map(|_| ()).map_err(no)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_step(&self, job: &str, action: &str, args: &Value, label: &str, state: &str, why: &str, scope: Option<&str>, now: i64) -> R<i64> {
        self.0.execute("INSERT INTO steps (job, action, args, label, state, why, scope, at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)", params![job, action, args.to_string(), label, state, why, scope, now]).map_err(no)?;
        let id = self.0.last_insert_rowid();
        self.0.execute("UPDATE jobs SET updated = ? WHERE id = ?", params![now, job]).map_err(no)?;
        Ok(id)
    }
    // From one state to the next, once: two yeses (computer and phone) run a step one time.
    pub fn move_step(&self, id: i64, from: &str, to: &str, result: &str) -> R<bool> {
        self.0.execute("UPDATE steps SET state = ?, result = ? WHERE id = ? AND state = ?", params![to, result, id, from]).map(|n| n == 1).map_err(no)
    }

    pub fn keep(&self, step: i64, all: &[Before]) -> R<()> {
        for b in all {
            self.0.execute("INSERT INTO kept (step, path, before, after) VALUES (?, ?, ?, ?)", params![step, b.path.to_string_lossy(), b.before, b.after]).map_err(no)?;
        }
        Ok(())
    }
    pub fn kept(&self, step: i64) -> R<Vec<Before>> {
        let mut q = self.0.prepare("SELECT path, before, after FROM kept WHERE step = ? ORDER BY id").map_err(no)?;
        q.query_map([step], |r| Ok(Before { path: PathBuf::from(r.get::<_, String>(0)?), before: r.get(1)?, after: r.get(2)? })).and_then(|r| r.collect()).map_err(no)
    }

    pub fn granted(&self, scope: &str) -> R<bool> {
        self.0.query_row("SELECT 1 FROM grants WHERE scope = ?", [scope], |_| Ok(())).optional().map(|x| x.is_some()).map_err(no)
    }
    pub fn grant(&self, scope: &str, now: i64) -> R<()> {
        self.0.execute("INSERT OR IGNORE INTO grants (scope, at) VALUES (?, ?)", params![scope, now]).map(|_| ()).map_err(no)
    }
    pub fn take_back(&self, scope: &str) -> R<()> {
        self.0.execute("DELETE FROM grants WHERE scope = ?", [scope]).map(|_| ()).map_err(no)
    }
    fn names(&self, sql: &str) -> R<Vec<String>> {
        let mut q = self.0.prepare(sql).map_err(no)?;
        q.query_map([], |r| r.get(0)).and_then(|r| r.collect()).map_err(no)
    }
    pub fn grants(&self) -> R<Vec<String>> {
        self.names("SELECT scope FROM grants ORDER BY at")
    }
    // Jobs that repeat, and ones Monk AI suggests. The window works out the next time (src/agent/plans.ts), in the user's own clock.
    pub fn plans(&self) -> R<Vec<Value>> {
        let mut q = self.0.prepare("SELECT id, body, next, on_ FROM plans ORDER BY next IS NULL, next").map_err(no)?;
        q.query_map([], |r| Ok(serde_json::json!({ "id": r.get::<_, String>(0)?, "body": serde_json::from_str::<Value>(&r.get::<_, String>(1)?).unwrap_or_default(), "next": r.get::<_, Option<i64>>(2)?, "on": r.get::<_, bool>(3)? })))
            .and_then(|r| r.collect())
            .map_err(no)
    }
    pub fn plan(&self, id: &str, body: &Value, next: Option<i64>, on: bool) -> R<()> {
        self.0.execute("INSERT OR REPLACE INTO plans (id, body, next, on_) VALUES (?, ?, ?, ?)", params![id, body.to_string(), next, on]).map(|_| ()).map_err(no)
    }
    pub fn unplan(&self, id: &str) -> R<()> {
        self.0.execute("DELETE FROM plans WHERE id = ?", [id]).map(|_| ()).map_err(no)
    }
    pub fn closed(&self) -> R<Vec<String>> {
        self.names("SELECT name FROM closed ORDER BY name")
    }
    pub fn close(&self, name: &str, on: bool) -> R<()> {
        let sql = if on { "INSERT OR IGNORE INTO closed (name) VALUES (?)" } else { "DELETE FROM closed WHERE name = ?" };
        self.0.execute(sql, [name.trim().to_lowercase()]).map(|_| ()).map_err(no)
    }
}
