// Plan 7b: the computer's copy of the phone's synced data. One row per record, its data sealed with the storage key.
// The whole file is SQLCipher with that key too, so table names, ids, times and counters are not readable either.
// Merge rule (same as the phone): a record replaces the stored one only when its updated_at is greater.
// Every stored change gets the next change number; the phone pulls "everything after N".
// store_id changes when the copy is deleted, so a paired phone knows to send everything again.
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crypto::{self, Key};

pub const TABLES: [&str; 9] = ["assistants", "projects", "conversations", "messages", "memories", "notes", "reminders", "events", "skills"];

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS records (tbl TEXT NOT NULL, id TEXT NOT NULL, updated_at INTEGER NOT NULL,
       deleted INTEGER NOT NULL, change_no INTEGER NOT NULL, sealed TEXT NOT NULL, PRIMARY KEY (tbl, id));
     CREATE INDEX IF NOT EXISTS records_by_change ON records (change_no);
     CREATE TABLE IF NOT EXISTS meta (store_id TEXT NOT NULL, last INTEGER NOT NULL);
     CREATE TABLE IF NOT EXISTS keycheck (sealed TEXT NOT NULL);";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub table: String,
    pub id: String,
    pub updated_at: i64,
    pub deleted: u8,
    pub data: Value,
}

pub struct Store {
    conn: Connection,
    key: Key,
    // The key could not read what was here, so it was renamed aside and this copy started empty.
    pub set_aside: bool,
}

// A database and the files SQLite may keep beside it.
const SIDES: [&str; 4] = ["", "-journal", "-wal", "-shm"];

fn beside(path: &Path, end: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(end);
    p.into()
}

fn raw_key(key: &Key) -> String {
    format!("x'{}'", key.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

pub(crate) fn keyed(path: &Path, key: &Key) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(&format!("PRAGMA key = \"{}\";", raw_key(key)))?;
    // The first read says whether the key fits.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
    Ok(conn)
}

fn is_plain(path: &Path) -> bool {
    let mut head = [0u8; 16];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"SQLite format 3\0"
}

// A plaintext store whose rows this key cannot open.
fn plain_of_another_key(path: &Path, key: &Key) -> bool {
    let check = Connection::open(path).and_then(|c| c.query_row("SELECT sealed FROM keycheck", [], |r| r.get::<_, String>(0)));
    check.is_ok_and(|c| crypto::open(key, &c).is_none())
}

// Never deletes: a key that comes back can still read the renamed file.
fn set_aside(path: &Path) -> rusqlite::Result<()> {
    let tag = format!("-lost-{}", new_store_id());
    for end in SIDES {
        let from = beside(path, end);
        if from.exists() {
            std::fs::rename(&from, beside(path, &format!("{tag}{end}"))).map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
        }
    }
    Ok(())
}

// An old plaintext store: an encrypted copy is built beside it, checked row by row, then renamed over it. The file at
// `path` is the whole old one or the whole new one at every moment. The old one is also kept as "-plain" until the
// next start has opened the new one.
fn encrypt(path: &Path, key: &Key) -> Result<(), Box<dyn std::error::Error>> {
    let new = beside(path, "-new");
    {
        let c = Connection::open(path)?;
        // Leaves no log beside the old file that could be taken for the new one's.
        c.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
        c.execute("ATTACH DATABASE ?1 AS enc KEY ?2", params![new.to_str().ok_or("path")?, raw_key(key)])?;
        c.query_row("SELECT sqlcipher_export('enc')", [], |_| Ok(()))?;
        let tables: Vec<String> = c.prepare("SELECT name FROM main.sqlite_master WHERE type = 'table'")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        for t in tables {
            let same = format!("SELECT (SELECT count(*) FROM main.{t}) = (SELECT count(*) FROM enc.{t}) AND NOT EXISTS (SELECT * FROM main.{t} EXCEPT SELECT * FROM enc.{t})");
            if !c.query_row(&same, [], |r| r.get::<_, bool>(0))? {
                return Err("the copy differs".into());
            }
        }
        c.execute_batch("DETACH DATABASE enc")?;
    }
    {
        let c = keyed(&new, key)?;
        let sound: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        // cipher_integrity_check answers one row for each bad page.
        if sound != "ok" || c.prepare("PRAGMA cipher_integrity_check")?.exists([])? {
            return Err("the copy is damaged".into());
        }
    }
    std::fs::copy(path, beside(path, "-plain"))?;
    std::fs::rename(&new, path)?;
    Ok(())
}

fn new_store_id() -> String {
    crypto::seal(&crate::keys::new_key(), b"id").chars().filter(|c| c.is_ascii_alphanumeric()).take(16).collect()
}

impl Store {
    pub fn open(path: &Path, key: Key) -> rusqlite::Result<Store> {
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        // Left by a start that stopped half way through encrypting.
        for end in SIDES {
            let _ = std::fs::remove_file(beside(path, &format!("-new{end}")));
        }
        let (existed, mut aside) = (path.exists(), false);
        if is_plain(path) && plain_of_another_key(path, &key) {
            set_aside(path)?;
            aside = true;
        }
        let was_plain = is_plain(path);
        // If encrypting fails (a full disk, a file held open), the old file is used as it is and the next start tries again.
        let unencrypted = was_plain && encrypt(path, &key).map_err(|e| eprintln!("The synced data was not encrypted: {e}")).is_err();
        let conn = if unencrypted {
            Connection::open(path)?
        } else {
            match keyed(path, &key) {
                Err(e) if e.sqlite_error_code() == Some(ErrorCode::NotADatabase) => {
                    set_aside(path)?;
                    aside = true;
                    keyed(path, &key)?
                }
                c => c?,
            }
        };
        conn.execute_batch(SCHEMA)?;
        let s = Store { conn, key, set_aside: aside };
        if s.conn.query_row("SELECT count(*) FROM meta", [], |r| r.get::<_, i64>(0))? == 0 {
            s.conn.execute("INSERT INTO meta (store_id, last) VALUES (?1, 0)", params![new_store_id()])?;
        }
        // A sealed check value says whether this storage key can read the rows. If it cannot (the key was lost or
        // replaced), the copy starts over under a new store id, so the paired phone sends everything again.
        let check: Option<String> = s.conn.query_row("SELECT sealed FROM keycheck", [], |r| r.get(0)).optional()?;
        if check.as_deref().and_then(|c| crypto::open(&s.key, c)).is_none() {
            if check.is_some() {
                s.clear()?;
            }
            s.conn.execute("DELETE FROM keycheck", [])?;
            s.conn.execute("INSERT INTO keycheck (sealed) VALUES (?1)", params![crypto::seal(&s.key, b"monk")])?;
        }
        // The plaintext copy goes once a later start has opened the encrypted one.
        if existed && !was_plain && !s.set_aside {
            let _ = std::fs::remove_file(beside(path, "-plain"));
        }
        Ok(s)
    }

    // The key for this computer's sealed files.
    pub fn file_key(&self) -> Key {
        crypto::file_key(&self.key)
    }

    pub fn store_id(&self) -> String {
        self.conn.query_row("SELECT store_id FROM meta", [], |r| r.get(0)).unwrap_or_default()
    }

    pub fn last(&self) -> i64 {
        self.conn.query_row("SELECT last FROM meta", [], |r| r.get(0)).unwrap_or(0)
    }

    // Stores the newer records; returns the last change number.
    pub fn push(&mut self, recs: &[Record]) -> rusqlite::Result<i64> {
        let tx = self.conn.transaction()?;
        let mut last: i64 = tx.query_row("SELECT last FROM meta", [], |r| r.get(0))?;
        for r in recs {
            if !TABLES.contains(&r.table.as_str()) {
                continue;
            }
            let stored: Option<i64> =
                tx.query_row("SELECT updated_at FROM records WHERE tbl = ?1 AND id = ?2", params![r.table, r.id], |x| x.get(0)).optional()?;
            if stored.is_some_and(|s| s >= r.updated_at) {
                continue;
            }
            last += 1;
            let sealed = crypto::seal(&self.key, r.data.to_string().as_bytes());
            tx.execute(
                "INSERT OR REPLACE INTO records (tbl, id, updated_at, deleted, change_no, sealed) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![r.table, r.id, r.updated_at, r.deleted, last, sealed],
            )?;
        }
        tx.execute("UPDATE meta SET last = ?1", params![last])?;
        tx.commit()?;
        Ok(last)
    }

    fn rows(&self, sql: &str, p: impl rusqlite::Params) -> rusqlite::Result<Vec<Record>> {
        let mut st = self.conn.prepare(sql)?;
        let rows = st.query_map(p, |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, u8>(3)?, r.get::<_, String>(4)?)))?;
        let mut out = vec![];
        for row in rows {
            let (table, id, updated_at, deleted, sealed) = row?;
            // A row that does not open under the storage key is skipped, never sent.
            let Some(data) = crypto::open(&self.key, &sealed).and_then(|b| serde_json::from_slice(&b).ok()) else { continue };
            out.push(Record { table, id, updated_at, deleted, data });
        }
        Ok(out)
    }

    pub fn pull(&self, after: i64, limit: usize) -> rusqlite::Result<Vec<Record>> {
        self.rows(
            "SELECT tbl, id, updated_at, deleted, sealed FROM records WHERE change_no > ?1 ORDER BY change_no LIMIT ?2",
            params![after, limit as i64],
        )
    }

    pub fn change_no_of(&self, r: &Record) -> Option<i64> {
        self.conn.query_row("SELECT change_no FROM records WHERE tbl = ?1 AND id = ?2", params![r.table, r.id], |x| x.get(0)).ok()
    }

    pub fn get(&self, table: &str, id: &str) -> Option<Record> {
        self.rows("SELECT tbl, id, updated_at, deleted, sealed FROM records WHERE tbl = ?1 AND id = ?2", params![table, id]).ok()?.pop()
    }

    // Every live record of one table.
    pub fn list(&self, table: &str) -> Vec<Record> {
        self.rows("SELECT tbl, id, updated_at, deleted, sealed FROM records WHERE tbl = ?1 AND deleted = 0", params![table]).unwrap_or_default()
    }

    // Deletes the copy, with any older copies of it kept beside it.
    pub fn wipe(&self) -> rusqlite::Result<()> {
        self.clear()?;
        let Some(path) = self.conn.path().filter(|p| !p.is_empty()).map(Path::new) else { return Ok(()) };
        let Some((dir, name)) = path.parent().zip(path.file_name().and_then(|n| n.to_str())) else { return Ok(()) };
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let file = e.file_name();
            if file.to_str().and_then(|f| f.strip_prefix(name)).is_some_and(|end| ["-plain", "-new", "-lost-"].iter().any(|x| end.starts_with(x))) {
                std::fs::remove_file(e.path()).map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
            }
        }
        Ok(())
    }

    // Change numbers keep counting up, and the store gets a new id.
    fn clear(&self) -> rusqlite::Result<()> {
        // One transaction: an empty copy under the old store id would never be refilled.
        self.conn.execute_batch("BEGIN")?;
        let done = self.conn.execute("DELETE FROM records", []).and_then(|_| self.conn.execute("UPDATE meta SET store_id = ?1", params![new_store_id()]));
        self.conn.execute_batch(if done.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
        done?;
        self.conn.execute_batch("VACUUM")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> Store {
        Store::open(Path::new(":memory:"), [3u8; 32]).unwrap()
    }
    fn note(id: &str, at: i64, title: &str, deleted: u8) -> Record {
        Record { table: "notes".into(), id: id.into(), updated_at: at, deleted, data: json!({ "title": title }) }
    }

    #[test]
    fn newer_wins_tie_keeps() {
        let mut s = store();
        s.push(&[note("n", 10, "first", 0)]).unwrap();
        s.push(&[note("n", 10, "same time", 0), note("n", 9, "older", 0)]).unwrap();
        assert_eq!(s.get("notes", "n").unwrap().data["title"], "first");
        s.push(&[note("n", 11, "newer", 0)]).unwrap();
        assert_eq!(s.get("notes", "n").unwrap().data["title"], "newer");
    }

    #[test]
    fn tombstone_beats_older_copy() {
        let mut s = store();
        s.push(&[note("n", 20, "", 1)]).unwrap();
        s.push(&[note("n", 15, "old live copy", 0)]).unwrap();
        assert_eq!(s.get("notes", "n").unwrap().deleted, 1);
        assert!(s.list("notes").is_empty());
    }

    #[test]
    fn pull_returns_changes_after_n_in_order() {
        let mut s = store();
        let a = s.push(&[note("a", 1, "a", 0), note("b", 1, "b", 0)]).unwrap();
        assert_eq!(a, 2);
        s.push(&[note("a", 2, "a2", 0)]).unwrap();
        let ids: Vec<_> = s.pull(1, 500).unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["b", "a"]);
        assert_eq!(s.pull(0, 1).unwrap().len(), 1);
    }

    #[test]
    fn wipe_makes_new_store_id_and_keeps_counting() {
        let mut s = store();
        s.push(&[note("a", 1, "a", 0)]).unwrap();
        let id = s.store_id();
        s.wipe().unwrap();
        assert_ne!(s.store_id(), id);
        assert!(s.pull(0, 500).unwrap().is_empty());
        assert_eq!(s.push(&[note("b", 1, "b", 0)]).unwrap(), 2);
    }

    #[test]
    fn unknown_tables_are_not_stored() {
        let mut s = store();
        s.push(&[Record { table: "settings".into(), id: "x".into(), updated_at: 1, deleted: 0, data: json!({}) }]).unwrap();
        assert!(s.pull(0, 500).unwrap().is_empty());
    }

    #[test]
    fn data_is_sealed_on_disk() {
        let mut s = store();
        s.push(&[note("n", 1, "secret plans", 0)]).unwrap();
        let raw: String = s.conn.query_row("SELECT sealed FROM records", [], |r| r.get(0)).unwrap();
        assert!(!raw.contains("secret"));
    }

    // Final review #3: a store opened with a different storage key cannot read its rows, so it starts over with a new
    // store id, and the paired phone sends everything again.
    #[test]
    fn a_store_opened_with_another_key_starts_over() {
        let p = std::env::temp_dir().join(format!("monk-store-{}.db", new_store_id()));
        let id = {
            let mut s = Store::open(&p, [3u8; 32]).unwrap();
            s.push(&[note("n", 1, "t", 0)]).unwrap();
            s.store_id()
        };
        let s = Store::open(&p, [4u8; 32]).unwrap();
        assert_ne!(s.store_id(), id);
        assert!(s.list("notes").is_empty());
        let again = Store::open(&p, [4u8; 32]).unwrap().store_id();
        assert_eq!(again, s.store_id());
    }

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("monk-store-{}", new_store_id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join("synced.db")
    }

    // A store as the app before encryption left it.
    fn plain_store(p: &Path, key: &Key) {
        let c = Connection::open(p).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute("INSERT INTO meta (store_id, last) VALUES ('oldstoreid', 2)", []).unwrap();
        c.execute("INSERT INTO keycheck (sealed) VALUES (?1)", params![crypto::seal(key, b"monk")]).unwrap();
        for (n, id) in ["first-note", "second-note"].iter().enumerate() {
            let sealed = crypto::seal(key, br#"{"title":"kept"}"#);
            c.execute("INSERT INTO records VALUES ('notes', ?1, 7, 0, ?2, ?3)", params![id, n as i64 + 1, sealed]).unwrap();
        }
    }

    fn readable(p: &Path) -> bool {
        let raw = std::fs::read(p).unwrap();
        let has = |w: &str| raw.windows(w.len()).any(|x| x == w.as_bytes());
        raw.starts_with(b"SQLite") || has("records") || has("first-note") || has("oldstoreid")
    }

    #[test]
    fn the_whole_file_is_encrypted() {
        let p = temp();
        let mut s = Store::open(&p, [3u8; 32]).unwrap();
        s.push(&[note("first-note", 1, "t", 0)]).unwrap();
        let id = s.store_id();
        drop(s);
        let raw = std::fs::read(&p).unwrap();
        assert!(!readable(&p) && !raw.windows(id.len()).any(|x| x == id.as_bytes()));
    }

    #[test]
    fn a_plaintext_store_is_encrypted_and_keeps_everything() {
        let p = temp();
        plain_store(&p, &[3u8; 32]);
        assert!(readable(&p));
        // As a start that stopped half way left it.
        std::fs::write(beside(&p, "-new"), b"half a copy").unwrap();
        std::fs::write(beside(&p, "-new-journal"), b"junk").unwrap();
        let s = Store::open(&p, [3u8; 32]).unwrap();
        assert!(!readable(&p) && !beside(&p, "-new").exists() && !s.set_aside);
        assert_eq!((s.store_id().as_str(), s.last()), ("oldstoreid", 2));
        let got = s.pull(0, 9).unwrap();
        assert_eq!(got.iter().map(|r| (r.id.as_str(), r.updated_at, r.data["title"].as_str())).collect::<Vec<_>>(), [("first-note", 7, Some("kept")), ("second-note", 7, Some("kept"))]);
        drop(s);
        // The plaintext copy stays for this run and goes at the next start.
        assert!(beside(&p, "-plain").exists());
        let s = Store::open(&p, [3u8; 32]).unwrap();
        assert!(!beside(&p, "-plain").exists());
        assert_eq!(s.pull(0, 9).unwrap().len(), 2);
    }

    #[test]
    fn rows_still_in_the_log_of_an_old_store_are_kept() {
        let (p, copy) = (temp(), temp());
        plain_store(&p, &[3u8; 32]);
        let c = Connection::open(&p).unwrap();
        c.execute_batch("PRAGMA journal_mode = WAL; INSERT INTO records SELECT 'notes', 'in-the-log', 8, 0, 3, sealed FROM records LIMIT 1").unwrap();
        // As a crash would leave it: copied while still open.
        for end in ["", "-wal"] {
            std::fs::copy(beside(&p, end), beside(&copy, end)).unwrap();
        }
        assert_eq!(Store::open(&copy, [3u8; 32]).unwrap().pull(0, 9).unwrap().len(), 3);
        assert!(!is_plain(&copy) && !beside(&copy, "-wal").exists());
    }

    #[test]
    fn a_failed_encryption_leaves_the_old_store_in_use() {
        let p = temp();
        plain_store(&p, &[3u8; 32]);
        // A folder where the new copy would be built.
        std::fs::create_dir(beside(&p, "-new")).unwrap();
        assert_eq!(Store::open(&p, [3u8; 32]).unwrap().pull(0, 9).unwrap().len(), 2);
        assert!(is_plain(&p));
        std::fs::remove_dir(beside(&p, "-new")).unwrap();
        assert_eq!(Store::open(&p, [3u8; 32]).unwrap().pull(0, 9).unwrap().len(), 2);
        assert!(!is_plain(&p));
    }

    fn lost(p: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(p.parent().unwrap()).unwrap().flatten().map(|e| e.path()).filter(|f| f.to_string_lossy().contains("-lost-")).collect()
    }

    #[test]
    fn a_wrong_key_renames_the_file_aside_and_delete_everything_removes_it() {
        for plain in [false, true] {
            let p = temp();
            if plain {
                plain_store(&p, &[3u8; 32]);
            } else {
                Store::open(&p, [3u8; 32]).unwrap().push(&[note("n", 1, "t", 0)]).unwrap();
            }
            let s = Store::open(&p, [4u8; 32]).unwrap();
            assert!(s.set_aside && s.pull(0, 9).unwrap().is_empty());
            let old = lost(&p);
            assert_eq!(old.len(), 1);
            // The right key still reads it.
            let copy = temp();
            std::fs::copy(&old[0], &copy).unwrap();
            assert!(!Store::open(&copy, [3u8; 32]).unwrap().pull(0, 9).unwrap().is_empty());
            std::fs::write(beside(&p, "-plain"), b"old").unwrap();
            s.wipe().unwrap();
            assert!(lost(&p).is_empty() && !beside(&p, "-plain").exists() && p.exists());
        }
    }

    // cargo test --release --lib speed -- --ignored --nocapture
    #[test]
    #[ignore]
    fn speed() {
        let dir = std::env::temp_dir().join(format!("monk-speed-{}", new_store_id()));
        let p = dir.join("synced.db");
        let recs: Vec<Record> = (0..5000).map(|i| note(&format!("n{i}"), 1, &"word ".repeat(100), 0)).collect();
        let timed = |what: &str, at: std::time::Instant| println!("{what}: {:.1} ms", at.elapsed().as_secs_f64() * 1000.0);
        let mut s = Store::open(&p, [3u8; 32]).unwrap();
        let at = std::time::Instant::now();
        s.push(&recs).unwrap();
        timed("push 5000", at);
        drop(s);
        let at = std::time::Instant::now();
        let s = Store::open(&p, [3u8; 32]).unwrap();
        timed("open", at);
        let at = std::time::Instant::now();
        assert_eq!(s.pull(0, 5000).unwrap().len(), 5000);
        timed("pull 5000", at);
        let file = [json!({ "kind": "document", "name": "a", "data": "x".repeat(20 << 20) })];
        let at = std::time::Instant::now();
        crate::attach::save(&dir, &[3u8; 32], "m1", &file).unwrap();
        timed("write 20 MB file", at);
        let at = std::time::Instant::now();
        assert_eq!(crate::attach::load(&dir, &[3u8; 32], "m1").len(), 1);
        timed("read 20 MB file", at);
        drop(s);
        let _ = std::fs::remove_file(&p);
        plain_store(&p, &[3u8; 32]);
        Connection::open(&p).unwrap().execute_batch("WITH RECURSIVE n(i) AS (SELECT 3 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
            INSERT INTO records SELECT 'notes', 'n' || i, 1, 0, i, (SELECT sealed FROM records LIMIT 1) FROM n").unwrap();
        let at = std::time::Instant::now();
        let s = Store::open(&p, [3u8; 32]).unwrap();
        timed("encrypt a 5000 record store", at);
        assert_eq!(s.pull(0, 9000).unwrap().len(), 5000);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
