// The window shows the phone app's own screens (built from the phone's code into ../src). What an iPhone does for
// them natively is done here: the encrypted database, files, secrets, downloads, the model, voice and web requests.
// Paths from the window are virtual: /doc/… is kept, /cache/… is thrown away at start, and nothing outside them opens.
use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use futures_util::StreamExt;
use rusqlite::{Connection, types::ValueRef};
use serde::Deserialize;
use serde_json::{Value, json};
use tauri::ipc::{Channel, InvokeBody, Request, Response};
use tokio::sync::Notify;

use crate::{Shared, crypto, keys, llama, link, tasks, voice};

type Res<T> = Result<T, String>;
const MAX_TEXT: u64 = 2_000_000;
const MAX_BODY: usize = 64_000_000;

pub struct Phone {
    db: Mutex<Option<Connection>>,
    // Work the window can stop, by the number it gave it.
    jobs: Mutex<HashMap<u32, Arc<Notify>>>,
    secrets: Mutex<Option<BTreeMap<String, String>>>,
    secret_key: crypto::Key,
    data: PathBuf,
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Phone {
    pub fn new(data: &Path, secret_key: crypto::Key) -> Phone {
        let p = Phone { db: Mutex::default(), jobs: Mutex::default(), secrets: Mutex::default(), secret_key, data: data.to_path_buf() };
        let _ = std::fs::remove_dir_all(p.data.join("app").join("cache"));
        for d in ["/doc", "/cache", "/doc/models"] {
            let _ = p.path(d).map(std::fs::create_dir_all);
        }
        p
    }

    // Models stay where 0.12 kept them, so nobody downloads one again.
    pub fn path(&self, virt: &str) -> Res<PathBuf> {
        let rel = virt.strip_prefix("file://").unwrap_or(virt).trim_start_matches('/');
        let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
        // On Windows a name with ':' or '\' could leave the folder or reach a hidden stream.
        let plain = parts.iter().all(|p| !p.contains(['\\', ':', '\0']) && matches!(Path::new(p).components().collect::<Vec<_>>()[..], [Component::Normal(_)]));
        match parts.split_first() {
            _ if !plain => Err("That path is not allowed.".into()),
            Some((&"doc", ["models", rest @ ..])) => Ok(rest.iter().fold(self.data.join("models"), |a, b| a.join(b))),
            Some((&("doc" | "cache"), _)) => Ok(parts.iter().fold(self.data.join("app"), |a, b| a.join(b))),
            _ => Err("That path is not allowed.".into()),
        }
    }

    fn with_db<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Res<T> {
        let db = self.db.lock().map_err(text)?;
        f(db.as_ref().ok_or("The database is not open.")?).map_err(text)
    }

    // The export file is named by its virtual path inside the SQL. Any other ATTACH would reach outside the app.
    fn sql(&self, sql: &str) -> Res<String> {
        let re = regex::Regex::new(r"(?i)\bATTACH\b(\s+DATABASE\s+'((?:[^']|'')+)')?").map_err(text)?;
        let mut out = String::new();
        let mut at = 0;
        // ATTACH is only ever its own statement; the word inside a chat arrives as a value, never in the SQL.
        for m in re.captures_iter(sql) {
            let (whole, file) = (m.get(0).unwrap(), m.get(2).ok_or("That is not allowed.")?);
            let real = self.path(&file.as_str().replace("''", "'"))?;
            out.push_str(&sql[at..whole.start()]);
            out.push_str(&format!("ATTACH DATABASE '{}'", real.to_string_lossy().replace('\'', "''")));
            at = whole.end();
        }
        out.push_str(&sql[at..]);
        Ok(out)
    }

    fn all(&self, sql: &str, values: &[Value]) -> Res<Vec<Value>> {
        let sql = self.sql(sql)?;
        self.with_db(|c| {
            let mut s = c.prepare_cached(&sql)?;
            let names: Vec<String> = s.column_names().map(|n| n.to_string()).collect();
            let mut rows = s.query(rusqlite::params_from_iter(values.iter().map(bind)))?;
            let mut out = vec![];
            while let Some(r) = rows.next()? {
                let mut o = serde_json::Map::new();
                for (i, n) in names.iter().enumerate() {
                    let v = match r.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(x) => json!(x),
                        ValueRef::Real(x) => json!(x),
                        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                        ValueRef::Blob(b) => json!(b),
                    };
                    o.insert(n.clone(), v);
                }
                out.push(Value::Object(o));
            }
            Ok(out)
        })
    }

    fn job(&self, id: u32) -> Arc<Notify> {
        self.jobs.lock().map(|mut j| j.entry(id).or_default().clone()).unwrap_or_default()
    }
    fn job_done(&self, id: u32) {
        let _ = self.jobs.lock().map(|mut j| j.remove(&id));
    }

    // Secrets are sealed in one file with a key from the system's own secure store: that store holds only short values
    // on Windows, and a connector's sign-in can be long.
    pub(crate) fn dir(&self) -> &Path {
        &self.data
    }
    pub(crate) fn key(&self) -> &crypto::Key {
        &self.secret_key
    }
    pub(crate) fn secrets<T>(&self, change: bool, f: impl FnOnce(&mut BTreeMap<String, String>) -> T) -> Res<T> {
        let file = self.data.join("secure.box");
        let mut s = self.secrets.lock().map_err(text)?;
        if s.is_none() {
            *s = Some(match std::fs::read_to_string(&file) {
                Ok(t) => serde_json::from_slice(&crypto::open(&self.secret_key, &t).ok_or("The saved keys could not be opened.")?).map_err(text)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
                Err(e) => return Err(text(e)),
            });
        }
        let mut next = s.clone().unwrap_or_default();
        let out = f(&mut next);
        if change {
            // Written beside the old one and swapped in, so a crash never leaves half a file.
            let part = file.with_extension("part");
            std::fs::write(&part, crypto::seal(&self.secret_key, &serde_json::to_vec(&next).map_err(text)?)).map_err(text)?;
            std::fs::rename(&part, &file).map_err(text)?;
            *s = Some(next);
        }
        Ok(out)
    }
}

fn bind(v: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match v {
        Value::Null => V::Null,
        Value::Bool(b) => V::Integer(*b as i64),
        Value::Number(n) => n.as_i64().map(V::Integer).unwrap_or_else(|| V::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => V::Text(s.clone()),
        other => V::Text(other.to_string()),
    }
}

type P<'a> = tauri::State<'a, Phone>;
type S<'a> = tauri::State<'a, Arc<Shared>>;

// ---------- database ----------
fn db_file(p: &Phone, name: &str) -> Res<PathBuf> {
    p.path(&format!("/doc/{name}"))
}

#[tauri::command(async)]
pub fn sql_open(p: P, name: String) -> Res<()> {
    let c = Connection::open(db_file(&p, &name)?).map_err(text)?;
    *p.db.lock().map_err(text)? = Some(c);
    Ok(())
}

#[tauri::command(async)]
pub fn sql_exec(p: P, sql: String) -> Res<()> {
    let sql = p.sql(&sql)?;
    p.with_db(|c| c.execute_batch(&sql))
}

#[tauri::command(async)]
pub fn sql_run(p: P, sql: String, values: Vec<Value>) -> Res<Value> {
    let sql = p.sql(&sql)?;
    p.with_db(|c| {
        let mut s = c.prepare_cached(&sql)?;
        // A statement that returns rows (INSERT … RETURNING, a PRAGMA) is stepped to its end like any other.
        let mut rows = s.query(rusqlite::params_from_iter(values.iter().map(bind)))?;
        while rows.next()?.is_some() {}
        Ok(json!({ "changes": c.changes(), "lastInsertRowId": c.last_insert_rowid() }))
    })
}

#[tauri::command(async)]
pub fn sql_all(p: P, sql: String, values: Vec<Value>) -> Res<Vec<Value>> {
    p.all(&sql, &values)
}

#[tauri::command(async)]
pub fn sql_delete(p: P, name: String) -> Res<()> {
    *p.db.lock().map_err(text)? = None;
    for end in ["", "-wal", "-shm", "-journal"] {
        gone(std::fs::remove_file(db_file(&p, &format!("{name}{end}"))?))?;
    }
    Ok(())
}

fn gone(r: std::io::Result<()>) -> Res<()> {
    r.or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }).map_err(text)
}

// ---------- files ----------
// The phone's code asks about files without waiting, so the window keeps this list and changes follow it here in order.
fn walk(real: &Path, virt: &str, out: &mut Vec<Value>) {
    for e in std::fs::read_dir(real).into_iter().flatten().flatten() {
        let (Ok(m), Ok(name)) = (e.metadata(), e.file_name().into_string()) else { continue };
        let v = format!("{virt}/{name}");
        let at = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64);
        let small = m.is_file() && m.len() < MAX_TEXT && [".json", ".txt"].iter().any(|x| name.ends_with(x));
        let body = small.then(|| std::fs::read_to_string(e.path()).ok()).flatten();
        out.push(json!({ "path": v, "dir": m.is_dir(), "size": if m.is_dir() { 0 } else { m.len() }, "at": at, "text": body }));
        if m.is_dir() {
            walk(&e.path(), &v, out);
        }
    }
}

#[tauri::command(async)]
pub fn phone_boot(p: P) -> Res<Value> {
    let mut files = vec![];
    for d in ["/doc", "/cache", "/doc/models"] {
        files.push(json!({ "path": d, "dir": true, "size": 0, "at": 0 }));
        walk(&p.path(d)?, d, &mut files);
    }
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let disks = sysinfo::Disks::new_with_refreshed_list();
    // The drive the data folder is on: the longest mount point it starts with.
    let free = disks.iter().filter(|d| p.data.starts_with(d.mount_point())).max_by_key(|d| d.mount_point().as_os_str().len()).map(|d| d.available_space());
    Ok(json!({ "files": files, "memory": sys.total_memory(), "free": free, "name": link::computer_name(), "os": std::env::consts::OS, "version": env!("CARGO_PKG_VERSION") }))
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum FileOp {
    Mkdir { path: String },
    Write { path: String, text: Option<String>, base64: Option<String> },
    Delete { path: String },
    Move { path: String, to: String },
    Copy { path: String, to: String },
}

// What the screens write to the cache (a recording, a file a task fetched) is sealed, bound to its path there; fs_read,
// pdf_read and save_file open it. Picked files are not: they can be second names of the person's own files.
// shortcut: a sealed file in a folder that is moved would not open; no screen moves a cache folder.
fn cache_name(p: &Phone, f: &Path) -> Option<String> {
    let rel = f.strip_prefix(p.data.join("app").join("cache")).ok()?;
    Some(format!("cache/{}", rel.to_string_lossy().replace('\\', "/")))
}

fn is_sealed(p: &Phone, f: &Path) -> bool {
    let mut head = [0u8; 6];
    cache_name(p, f).is_some() && std::fs::File::open(f).and_then(|mut x| std::io::Read::read_exact(&mut x, &mut head)).is_ok() && head == crypto::FILE_MAGIC
}

fn write_file(p: &Phone, f: &Path, bytes: Vec<u8>) -> Res<()> {
    let bytes = match cache_name(p, f) {
        Some(name) => crypto::seal_file(&crypto::file_key(&p.secret_key), &name, &bytes),
        None => bytes,
    };
    std::fs::write(f, bytes).map_err(text)
}

fn read_file(p: &Phone, f: &Path) -> Res<Vec<u8>> {
    let raw = std::fs::read(f).map_err(text)?;
    match cache_name(p, f) {
        Some(name) if raw.starts_with(crypto::FILE_MAGIC) => crypto::open_file(&crypto::file_key(&p.secret_key), &name, &raw).ok_or_else(|| "That file could not be opened.".into()),
        _ => Ok(raw),
    }
}

fn file_op(p: &Phone, op: FileOp) -> Res<()> {
    let ready = |f: &Path| f.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(text);
    match op {
        FileOp::Mkdir { path } => std::fs::create_dir_all(p.path(&path)?).map_err(text),
        FileOp::Write { path, text: t, base64 } => {
            let f = p.path(&path)?;
            ready(&f)?;
            let bytes = match base64 {
                Some(b) => B64.decode(b).map_err(text)?,
                None => t.unwrap_or_default().into_bytes(),
            };
            write_file(p, &f, bytes)
        }
        FileOp::Delete { path } => {
            let f = p.path(&path)?;
            // The three folders themselves always stay.
            if ["/doc", "/cache", "/doc/models"].iter().any(|d| p.path(d).as_deref() == Ok(&f)) {
                return Err("That folder stays.".into());
            }
            gone(if f.is_dir() { std::fs::remove_dir_all(f) } else { std::fs::remove_file(f) })
        }
        FileOp::Move { path, to } => {
            let (a, b) = (p.path(&path)?, p.path(&to)?);
            ready(&b)?;
            // A sealed file is bound to its path, so it is sealed again under the new one.
            if a != b && is_sealed(p, &a) {
                write_file(p, &b, read_file(p, &a)?)?;
                return std::fs::remove_file(a).map_err(text);
            }
            std::fs::rename(a, b).map_err(text)
        }
        FileOp::Copy { path, to } => {
            let (a, b) = (p.path(&path)?, p.path(&to)?);
            ready(&b)?;
            if is_sealed(p, &a) {
                return write_file(p, &b, read_file(p, &a)?);
            }
            std::fs::copy(a, b).map(|_| ()).map_err(text)
        }
    }
}

#[tauri::command(async)]
pub fn fs_op(p: P, op: FileOp) -> Res<()> {
    file_op(&p, op)
}

// What is in a folder now, after something here (not the window) changed it.
#[tauri::command(async)]
pub fn fs_list(p: P, path: String) -> Res<Vec<Value>> {
    let mut out = vec![];
    walk(&p.path(&path)?, path.trim_end_matches('/'), &mut out);
    Ok(out)
}

// A PDF's text, as the phone's own reader gives it.
#[tauri::command(async)]
pub fn pdf_read(p: P, path: String) -> Res<Value> {
    let bytes = read_file(&p, &p.path(&path)?)?;
    let doc = lopdf::Document::load_mem(&bytes);
    let locked = doc.as_ref().is_ok_and(|d| d.is_encrypted()) || matches!(doc, Err(lopdf::Error::InvalidPassword));
    let words = if locked { String::new() } else { crate::attach::pdf_text(&bytes).unwrap_or_default() };
    Ok(json!({ "pages": doc.map(|d| d.get_pages().len()).unwrap_or(0), "text": words, "locked": locked }))
}

#[tauri::command]
pub fn notify(app: tauri::AppHandle, title: String, body: String) -> Res<()> {
    use tauri_plugin_notification::NotificationExt;
    app.notification().builder().title(title).body(body).show().map_err(text)
}

#[tauri::command(async)]
pub fn fs_read(p: P, path: String) -> Res<Response> {
    read_file(&p, &p.path(&path)?).map(Response::new)
}

#[tauri::command(async)]
pub fn fs_size(p: P, path: String) -> Res<Option<u64>> {
    Ok(std::fs::metadata(p.path(&path)?).ok().map(|m| m.len()))
}

// A file the person picks. It is linked, not copied, when it is on the same drive: a model can be many gigabytes.
#[tauri::command]
pub async fn pick_files(app: tauri::AppHandle, p: P<'_>, kinds: Vec<String>, many: bool) -> Res<Vec<Value>> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut d = app.dialog().file();
    if !kinds.is_empty() {
        d = d.add_filter("Files", &kinds.iter().map(String::as_str).collect::<Vec<_>>());
    }
    if many {
        d.pick_files(move |f| drop(tx.send(f.unwrap_or_default())));
    } else {
        d.pick_file(move |f| drop(tx.send(f.into_iter().collect())));
    }
    let picked: Vec<PathBuf> = rx.await.map_err(text)?.into_iter().filter_map(|f| f.into_path().ok()).collect();
    let cache = p.path("/cache")?;
    tokio::task::spawn_blocking(move || {
        picked.iter().enumerate().map(|(i, from)| {
            let name = from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let dir = format!("picked-{}-{i}", crate::now_ms());
            std::fs::create_dir_all(cache.join(&dir)).map_err(text)?;
            let to = cache.join(&dir).join(&name);
            std::fs::hard_link(from, &to).or_else(|_| std::fs::copy(from, &to).map(|_| ())).map_err(text)?;
            let mut head = [0u8; 4];
            let _ = std::fs::File::open(&to).and_then(|mut f| std::io::Read::read(&mut f, &mut head));
            Ok(json!({ "path": format!("/cache/{dir}/{name}"), "name": name, "size": std::fs::metadata(&to).map_err(text)?.len(), "head": head }))
        }).collect()
    }).await.map_err(text)?
}

// What the share sheet is for on a phone: the person says where the file goes. False when they cancel.
#[tauri::command]
pub async fn save_file(app: tauri::AppHandle, p: P<'_>, path: String) -> Res<bool> {
    use tauri_plugin_dialog::DialogExt;
    let from = p.path(&path)?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().set_file_name(from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()).save_file(move |f| drop(tx.send(f)));
    let Some(to) = rx.await.map_err(text)?.and_then(|f| f.into_path().ok()) else { return Ok(false) };
    if is_sealed(&p, &from) {
        return std::fs::write(to, read_file(&p, &from)?).map(|_| true).map_err(text);
    }
    tokio::fs::copy(from, to).await.map(|_| true).map_err(text)
}

// ---------- secrets ----------
#[tauri::command(async)]
pub fn secret_get(p: P, name: String) -> Res<Option<String>> {
    p.secrets(false, |s| s.get(&name).cloned())
}
#[tauri::command(async)]
pub fn secret_set(shared: S, p: P, name: String, value: Option<String>) -> Res<()> {
    p.secrets(true, |s| match &value {
        Some(v) => drop(s.insert(name.clone(), v.clone())),
        None => drop(s.remove(&name)),
    })?;
    if let Some(v) = value {
        key_moved(&shared.vault, &shared.data_dir, &name, &v);
    }
    Ok(())
}

// ---------- network ----------
#[tauri::command]
pub fn job_stop(p: P, id: u32) {
    // notify_one keeps a stop that comes just before the work starts to wait for it.
    p.job(id).notify_one();
}

#[derive(Deserialize)]
pub struct Ask {
    url: String,
    method: Option<String>,
    headers: Option<HashMap<String, String>>,
    body: Option<String>,
}

fn web_url(u: &str) -> Res<reqwest::Url> {
    let u = reqwest::Url::parse(u).map_err(text)?;
    if matches!(u.scheme(), "http" | "https") { Ok(u) } else { Err("Only web addresses can be opened.".into()) }
}

// The page's own fetch may not read other sites, so web requests go from here. Answer: the length of a JSON head
// (4 bytes), the head, then the body.
#[tauri::command]
pub async fn http(p: P<'_>, id: u32, ask: Ask) -> Res<Response> {
    let _work = crate::updates::work();
    let stop = p.job(id);
    let work = async {
        let method = reqwest::Method::from_bytes(ask.method.as_deref().unwrap_or("GET").as_bytes()).map_err(text)?;
        let mut q = reqwest::Client::new().request(method, web_url(&ask.url)?);
        for (k, v) in ask.headers.unwrap_or_default() {
            q = q.header(k, v);
        }
        if let Some(b) = ask.body {
            q = q.body(b);
        }
        let r = q.send().await.map_err(|_| "Network request failed".to_string())?;
        let headers: Vec<(String, String)> = r.headers().iter().map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
        let head = json!({ "status": r.status().as_u16(), "url": r.url().as_str(), "headers": headers }).to_string().into_bytes();
        let mut out = (head.len() as u32).to_le_bytes().to_vec();
        out.extend(head);
        let mut s = r.bytes_stream();
        while let Some(c) = s.next().await {
            out.extend(c.map_err(|_| "Network request failed".to_string())?);
            if out.len() > MAX_BODY {
                return Err("The answer is too big.".into());
            }
        }
        Ok(Response::new(out))
    };
    let r = tokio::select! { r = work => r, _ = stop.notified() => Err("Aborted".into()) };
    p.job_done(id);
    r
}

#[tauri::command]
pub async fn fetch_file(p: P<'_>, id: u32, url: String, path: String, on: Channel<Value>) -> Res<u64> {
    let _work = crate::updates::work();
    let stop = p.job(id);
    let to = p.path(&path)?;
    let work = async {
        use tokio::io::AsyncWriteExt;
        if let Some(d) = to.parent() {
            tokio::fs::create_dir_all(d).await.map_err(text)?;
        }
        let r = reqwest::get(web_url(&url)?).await.map_err(|_| "Download failed. Check your connection.".to_string())?;
        if !r.status().is_success() {
            return Err(format!("Download failed ({}).", r.status().as_u16()));
        }
        let total = r.content_length().unwrap_or(0);
        let mut f = tokio::fs::File::create(&to).await.map_err(text)?;
        let (mut got, mut said) = (0u64, std::time::Instant::now());
        let mut s = r.bytes_stream();
        while let Some(c) = s.next().await {
            let c = c.map_err(|_| "Download stopped. Try again.".to_string())?;
            f.write_all(&c).await.map_err(text)?;
            got += c.len() as u64;
            if said.elapsed().as_millis() > 200 {
                said = std::time::Instant::now();
                let _ = on.send(json!({ "got": got, "total": total }));
            }
        }
        f.flush().await.map_err(text)?;
        let _ = on.send(json!({ "got": got, "total": total.max(got) }));
        Ok(got)
    };
    let r = tokio::select! { r = work => r, _ = stop.notified() => Err("Stopped".into()) };
    p.job_done(id);
    r
}

#[tauri::command(async)]
pub fn unpack(p: P, path: String, to: String) -> Res<()> {
    let _work = crate::updates::work();
    let f = std::fs::File::open(p.path(&path)?).map_err(text)?;
    // unpack_in's rule applies: an entry that would land outside the folder is skipped, not written.
    tar::Archive::new(bzip2::read::BzDecoder::new(std::io::BufReader::new(f))).unpack(p.path(&to)?).map_err(text)
}

// ---------- the model ----------
// The same model server the paired phone uses, so only one model is ever in memory.
#[tauri::command]
pub async fn llm_start(shared: S<'_>, p: P<'_>, path: String, name: String, context: u32, gpu_layers: Option<u32>) -> Res<Value> {
    let file = p.path(&path)?;
    let mut st = shared.state.lock().await;
    let context = llama::context_or_default(Some(context));
    if !st.server.as_ref().is_some_and(|s| s.context == context && s.model == file && s.gpu_layers == gpu_layers) {
        st.server = None;
        st.model_name = None;
        st.loading = true;
        let r = llama::start(&llama::binary_in(&shared.resource_dir), &file, context, gpu_layers).await;
        st.loading = false;
        st.server = Some(r?);
        st.model_name = Some(name);
    }
    let sees = st.server.as_ref().is_some_and(|s| s.can_see);
    Ok(json!({ "sees": sees, "metadata": crate::gguf::facts(&file) }))
}

#[tauri::command]
pub async fn llm_stop(shared: S<'_>, p: P<'_>, path: String) -> Res<()> {
    let file = p.path(&path)?;
    let mut st = shared.state.lock().await;
    // A newer model may have taken its place already.
    if st.server.as_ref().is_some_and(|s| s.model == file) {
        st.server = None;
        st.model_name = None;
    }
    Ok(())
}

#[tauri::command]
pub async fn llm_chat(shared: S<'_>, p: P<'_>, id: u32, body: Value, on: Channel<Value>) -> Res<()> {
    let stop = p.job(id);
    let (port, key) = shared.state.lock().await.server.as_ref().map(|s| (s.port, s.api_key.clone())).ok_or("No model is running.")?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(64);
    tokio::spawn(link::chat(port, key, body, tx));
    loop {
        tokio::select! {
            v = rx.recv() => match v { Some(v) => drop(on.send(v)), None => break },
            // Dropping rx ends link::chat, which closes the stream, which stops llama-server.
            _ = stop.notified() => break,
        }
    }
    p.job_done(id);
    Ok(())
}

// What 0.12.1 and older kept outside the synced data, for the first start of the phone's screens: the speech models and
// imported models get a second name (a hard link, no copy) where the new screens look, and the search key is handed over.
// The old files stay, so going back to the old version still works, except the search key, which leaves the old store once
// it is saved in the new one.
#[tauri::command(async)]
pub fn old_things(shared: S, p: P) -> Res<Value> {
    let models = p.path("/doc/models")?;
    std::fs::create_dir_all(&models).map_err(text)?;
    for (old, size) in [("speech", "base"), ("speech-tiny", "tiny"), ("speech-small", "small")] {
        if !crate::voice::ready(&shared.data_dir, old) {
            continue;
        }
        let to = models.join(format!("speech-{size}"));
        std::fs::create_dir_all(&to).map_err(text)?;
        for f in crate::voice::files(old) {
            let _ = std::fs::hard_link(crate::voice::dir(&shared.data_dir, old).join(f.name), to.join(f.name));
        }
    }
    let mut imports = vec![];
    for (i, m) in crate::imported::load(&shared.data_dir).into_iter().enumerate() {
        let file = format!("imported-{}{i}.gguf", crate::now_ms());
        // shortcut: a model on another drive cannot be linked and would need a full copy; it is imported again by hand.
        if std::fs::hard_link(&m.path, models.join(&file)).is_ok() {
            let bytes = std::fs::metadata(models.join(&file)).map(|x| x.len()).unwrap_or(0);
            imports.push(json!({ "file": file, "name": m.name, "path": m.path, "bytes": bytes }));
        }
    }
    // The key may already be moved (an earlier try that failed further on): then it is read from where it went.
    let web = match crate::web_id(&shared.data_dir) {
        Some(id) => {
            let key = match crate::old_key(&shared.vault) {
                Some(k) => Some(k),
                None => p.secrets(false, |s| s.get(&format!("monk.web.key.{id}")).cloned())?,
            };
            key.map(|key| json!({ "id": id, "key": key }))
        }
        None => None,
    };
    Ok(json!({ "imports": imports, "web": web }))
}

// The old search key leaves the system's store only once that same key is saved in the new place.
fn key_moved(v: &dyn keys::Vault, dir: &Path, name: &str, value: &str) {
    if crate::web_id(dir).is_some_and(|id| name == format!("monk.web.key.{id}")) && crate::old_key(v).as_deref() == Some(value) {
        v.set("web-search", b"");
    }
}

// What 0.12.1 wrote about chats outside the synced copy: attached files, usage, and recordings a crash left behind.
pub(crate) fn forget_chat_files(dir: &Path) -> Res<()> {
    let attachments = gone(std::fs::remove_dir_all(dir.join("attachments")));
    let usage = gone(std::fs::remove_file(dir.join("usage.jsonl")));
    let mut clips = Ok(());
    for e in std::fs::read_dir(dir.join("voice")).into_iter().flatten().flatten() {
        if e.path().extension().is_some_and(|x| x == "wav") {
            clips = clips.and(gone(std::fs::remove_file(e.path())));
        }
    }
    attachments.and(usage).and(clips)
}

// "Delete everything" on this computer also takes what only 0.12.1 used. Models and the pairing stay.
fn forget_old(v: &dyn keys::Vault, dir: &Path) -> Res<()> {
    let files = forget_chat_files(dir);
    // web.json stays when the key could not be cleared, so the next try knows there is one.
    let cleared = crate::old_key(v).map_or_else(|| v.get("web-search").is_ok(), |_| v.set("web-search", b""));
    let web = if cleared { gone(std::fs::remove_file(dir.join("web.json"))) } else if dir.join("web.json").exists() { Err("The old search key could not be deleted.".into()) } else { Ok(()) };
    files.and(web)
}

// What the 0.12.1 window kept in localStorage.
const FORGET_OLD_WINDOW: &str = "['lastModel','tuning','think','web','pins','speech','voice','readAloud','memo','memoSent','news'].forEach((k)=>localStorage.removeItem('monk.'+k))";

fn ask_here(store: &Mutex<crate::store::Store>, v: &dyn keys::Vault, dir: &Path, op: &str, body: Value) -> Res<Vec<Value>> {
    match op {
        "sync.push" | "sync.pull" => Ok(link::sync_lines(store, op, &body)),
        "sync.wipe" => {
            let old = forget_old(v, dir);
            let lines = link::sync_lines(store, op, &body);
            // An error line tells the window that not everything is gone.
            Ok(match old {
                Ok(()) => lines,
                Err(e) => vec![json!({ "error": e })],
            })
        }
        "task" => Ok(vec![tasks::dispatch(&body, dir)]),
        _ => Err("unknown".into()),
    }
}

// This computer's own usage, as the window last wrote it down (computer/over/src/computer/phoneData.ts).
pub fn own_usage(p: &Phone) -> Value {
    let rows = p.all("SELECT value FROM settings WHERE key = 'usage.own'", &[]);
    rows.ok().and_then(|r| serde_json::from_str(r.first()?["value"].as_str()?).ok()).unwrap_or(Value::Null)
}

// The reply being written in the window, for a paired phone that listens.
#[tauri::command]
pub fn live_say(shared: S, live: Value) {
    let _ = shared.live.send(json!({ "chat": live["chat"], "text": live["text"] }));
}

// What the paired phone sent about itself, for the window (mirror.rs).
#[tauri::command(async)]
pub fn phone_state(p: P) -> Value {
    crate::mirror::shown(&p)
}

// What the paired phone asks this computer over the network, asked by the window here: sync and computer tasks.
#[tauri::command(async)]
pub fn local_ask(window: tauri::WebviewWindow, shared: S, p: P, op: String, body: Value) -> Res<Vec<Value>> {
    use tauri::Manager;
    // The next start runs the upgrade again, which must not bring the old window's choices back.
    let mut jobs = Ok(());
    if op == "sync.wipe" {
        let _ = window.eval(FORGET_OLD_WINDOW);
        crate::mirror::forget(&p)?;
        jobs = forget_jobs(window.app_handle(), &shared.data_dir, true);
    }
    let news = op == "sync.push" && body["records"].as_array().is_some_and(|r| !r.is_empty());
    let out = ask_here(&shared.store, &shared.vault, &shared.data_dir, &op, body);
    if news {
        let _ = shared.live.send(json!({ "news": true }));
    }
    // An error line tells the window that not everything is gone.
    jobs.map_or_else(|e| Ok(vec![json!({ "error": e })]), |()| out)
}

// The jobs, and older files of them that did not open. all: see Agent::wipe.
pub(crate) fn forget_jobs(app: &tauri::AppHandle, dir: &Path, all: bool) -> Res<()> {
    use tauri::Manager;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with("agent-old-") {
            gone(std::fs::remove_file(e.path()))?;
        }
    }
    app.try_state::<std::sync::Arc<crate::agent::Agent>>().map_or(Ok(()), |a| a.wipe(all))
}

// ---------- voice ----------
const MONK_WAV: &[u8] = include_bytes!("../monk.wav");

// The published encoder hears only the first second of a clip; its length is at byte 355 (phone's monkSpeech.ts).
fn hear_whole_clip(encoder: &Path) -> Res<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let samples = ((MONK_WAV.len() - 44) / 2) as u64;
    let mut f = std::fs::File::options().read(true).write(true).open(encoder).map_err(text)?;
    let mut now = [0u8; 8];
    f.seek(SeekFrom::Start(355)).and_then(|_| f.read_exact(&mut now)).map_err(text)?;
    if now == [128, 97, 0, 0, 0, 0, 0, 0] {
        f.seek(SeekFrom::Start(355)).and_then(|_| f.write_all(&samples.to_le_bytes()[..3])).map_err(text)?;
    }
    Ok(())
}

fn pocket_args(dir: &Path, clip: &Path, out: &Path, words: &str) -> Vec<String> {
    let f = |n: &str| dir.join(n).to_string_lossy().into_owned();
    vec![
        format!("--pocket-lm-flow={}", f("lm_flow.int8.onnx")),
        format!("--pocket-lm-main={}", f("lm_main.int8.onnx")),
        format!("--pocket-encoder={}", f("encoder.onnx")),
        format!("--pocket-decoder={}", f("decoder.int8.onnx")),
        format!("--pocket-text-conditioner={}", f("text_conditioner.onnx")),
        format!("--pocket-vocab-json={}", f("vocab.json")),
        format!("--pocket-token-scores-json={}", f("token_scores.json")),
        format!("--reference-audio={}", clip.to_string_lossy()),
        "--num-steps=5".into(),
        "--num-threads=4".into(),
        format!("--output-filename={}", out.to_string_lossy()),
        // After "--" nothing is read as an option, whatever the answer starts with.
        words.trim_start_matches('-').to_string(),
    ]
}

#[tauri::command]
pub async fn monk_say(shared: S<'_>, p: P<'_>, dir: String, words: String) -> Res<Response> {
    let dir = p.path(&dir)?;
    hear_whole_clip(&dir.join("encoder.onnx"))?;
    let n = crate::now_ms();
    let (clip, out) = (p.path("/cache/monk.wav")?, p.path(&format!("/cache/said-{n}-{}.wav", rand::random::<u32>()))?);
    if !clip.exists() {
        std::fs::write(&clip, MONK_WAV).map_err(text)?;
    }
    let r = voice::run(&voice::program(&shared.resource_dir, "sherpa-onnx-offline-tts"), &pocket_args(&dir, &clip, &out, &words)).await;
    let bytes = std::fs::read(&out);
    let _ = std::fs::remove_file(&out);
    r?;
    bytes.map(Response::new).map_err(|_| "Monk's voice could not speak this.".into())
}

// 16 kHz mono WAV in the raw body; the model's folder and the language in headers.
#[tauri::command]
pub async fn hear(shared: S<'_>, p: P<'_>, request: Request<'_>) -> Res<String> {
    let InvokeBody::Raw(wav) = request.body() else { return Err("No recording.".into()) };
    let h = |k: &str| request.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let (dir, size, lang) = (p.path(&h("x-dir"))?, h("x-size"), voice::language(&h("x-lang")));
    if !["tiny", "base", "small"].contains(&size.as_str()) {
        return Err("unknown speech model".into());
    }
    let file = p.path(&format!("/cache/heard-{}.wav", rand::random::<u32>()))?;
    std::fs::write(&file, wav).map_err(text)?;
    let kind = if size == "base" { "speech".into() } else { format!("speech-{size}") };
    let out = voice::run(&voice::program(&shared.resource_dir, "sherpa-onnx-offline"), &voice::speech_args(&dir, &kind, &file, &lang)).await;
    let _ = std::fs::remove_file(&file);
    Ok(voice::heard(&out?))
}

pub fn secret_key(vault: &dyn keys::Vault, dir: &Path) -> crypto::Key {
    keys::load_or_create(vault, "secrets", dir).0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone() -> Phone {
        let d = std::env::temp_dir().join(format!("monk-phone-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&d).unwrap();
        Phone::new(&d, [3u8; 32])
    }

    #[test]
    fn paths_stay_inside() {
        let p = phone();
        assert_eq!(p.path("file:///doc/models/a.gguf").unwrap(), p.data.join("models").join("a.gguf"));
        assert_eq!(p.path("/cache/x/y.wav").unwrap(), p.data.join("app").join("cache").join("x").join("y.wav"));
        for bad in ["/doc/../secure.box", "/doc/..", "/etc/passwd", "", "/", "/doc/a\\..\\b", "/doc/C:/x", "/doc/a:b", "/doc/./x"] {
            assert!(p.path(bad).is_err(), "{bad}");
        }
        assert!(file_op(&p, FileOp::Delete { path: "/doc".into() }).is_err());
        assert!(file_op(&p, FileOp::Delete { path: "/doc/models/".into() }).is_err());
    }

    #[test]
    fn cache_files_are_sealed_and_picked_files_are_left_alone() {
        let p = phone();
        let write = |path: &str| FileOp::Write { path: path.into(), text: Some("secret words".into()), base64: None };
        let get = |path: &str| read_file(&p, &p.path(path).unwrap());
        let raw = |path: &str| std::fs::read(p.path(path).unwrap()).unwrap();
        file_op(&p, write("/cache/a.txt")).unwrap();
        file_op(&p, FileOp::Copy { path: "/cache/a.txt".into(), to: "/cache/b.txt".into() }).unwrap();
        file_op(&p, FileOp::Move { path: "/cache/a.txt".into(), to: "/cache/x/c.txt".into() }).unwrap();
        for f in ["/cache/b.txt", "/cache/x/c.txt"] {
            assert!(raw(f).starts_with(crypto::FILE_MAGIC) && !raw(f).windows(6).any(|w| w == b"secret"), "{f}");
            assert_eq!(get(f).unwrap(), b"secret words");
        }
        std::fs::copy(p.path("/cache/b.txt").unwrap(), p.path("/cache/x/c.txt").unwrap()).unwrap();
        assert!(get("/cache/x/c.txt").is_err());
        // The person's own file, linked in by the picker, is read and never rewritten.
        let own = p.data.join("own.txt");
        std::fs::write(&own, "mine").unwrap();
        std::fs::hard_link(&own, p.path("/cache/picked.txt").unwrap()).unwrap();
        assert_eq!(get("/cache/picked.txt").unwrap(), b"mine");
        assert_eq!(std::fs::read(&own).unwrap(), b"mine");
        file_op(&p, write("/doc/kept.txt")).unwrap();
        assert_eq!(raw("/doc/kept.txt"), b"secret words");
    }

    #[test]
    fn the_database_is_encrypted_and_exports_open() {
        let p = phone();
        *p.db.lock().unwrap() = Some(Connection::open(db_file(&p, "monk.db").unwrap()).unwrap());
        let key = format!("PRAGMA key = \"x'{}'\";", "ab".repeat(32));
        p.with_db(|c| c.execute_batch(&format!("{key} CREATE TABLE t(a, b); INSERT INTO t VALUES ('my secret chat', 2.5);"))).unwrap();
        assert!(p.all("PRAGMA cipher_version;", &[]).unwrap()[0]["cipher_version"].is_string());
        assert_eq!(p.all("SELECT * FROM t WHERE b > ?", &[json!(2)]).unwrap(), vec![json!({ "a": "my secret chat", "b": 2.5 })]);
        let sql = p.sql("ATTACH DATABASE '/cache/it''s.monk' AS exp KEY 'pass'; SELECT sqlcipher_export('exp'); DETACH DATABASE exp;").unwrap();
        p.with_db(|c| c.execute_batch(&sql)).unwrap();
        for f in ["/doc/monk.db", "/cache/it's.monk"] {
            let raw = std::fs::read(p.path(f).unwrap()).unwrap();
            assert!(raw.len() > 1000 && !raw.starts_with(b"SQLite") && !raw.windows(9).any(|w| w == b"my secret"), "{f}");
        }
        for bad in ["ATTACH DATABASE 'C:/x.db' AS x", "attach database '/doc/../../x' as x", "ATTACH '/etc/x' AS x", "ATTACH DATABASE ? AS x"] {
            assert!(p.sql(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn secrets_survive_and_are_sealed() {
        let p = phone();
        p.secrets(true, |s| s.insert("token".into(), "abc123".repeat(1000))).unwrap();
        assert!(!std::fs::read_to_string(p.data.join("secure.box")).unwrap().contains("token"));
        let again = Phone::new(&p.data, [3u8; 32]);
        assert_eq!(again.secrets(false, |s| s.get("token").map(|t| t.len())).unwrap(), Some(6000));
        // With the wrong key nothing is read, and nothing is written over what is there.
        let wrong = Phone::new(&p.data, [4u8; 32]);
        assert!(wrong.secrets(true, |s| s.insert("x".into(), "y".into())).is_err());
        assert!(again.secrets(false, |s| s.contains_key("token")).unwrap());
    }

    #[derive(Default)]
    struct Mem(Mutex<BTreeMap<String, Vec<u8>>>);
    impl keys::Vault for Mem {
        fn get(&self, n: &str) -> Result<Option<Vec<u8>>, ()> {
            Ok(self.0.lock().unwrap().get(n).cloned())
        }
        fn set(&self, n: &str, v: &[u8]) -> bool {
            self.0.lock().unwrap().insert(n.into(), v.to_vec());
            true
        }
    }

    // A data folder as 0.12.1 left it, with a search key in the system's store.
    fn old_data() -> (Phone, Mem) {
        let (p, v) = (phone(), Mem::default());
        for d in ["attachments", "voice/speech", "models"] {
            std::fs::create_dir_all(p.data.join(d)).unwrap();
        }
        for f in ["web.json", "attachments/m1.json", "usage.jsonl", "voice/heard-0.wav", "voice/speech/model.onnx", "models/a.gguf", "pairing.key", "imported.json"] {
            std::fs::write(p.data.join(f), r#"{"provider":"exa"}"#).unwrap();
        }
        keys::Vault::set(&v, "web-search", b"test-key");
        keys::Vault::set(&v, "pairing", &[1u8; 32]);
        (p, v)
    }

    #[test]
    fn delete_everything_takes_what_the_old_app_left() {
        let (p, v) = old_data();
        let store = Mutex::new(crate::store::Store::open(Path::new(":memory:"), [5u8; 32]).unwrap());
        let out = ask_here(&store, &v, &p.data, "sync.wipe", json!({})).unwrap();
        assert!(out[0]["storeId"].is_string(), "{out:?}");
        for f in ["web.json", "attachments", "usage.jsonl", "voice/heard-0.wav"] {
            assert!(!p.data.join(f).exists(), "{f}");
        }
        assert_eq!(crate::old_key(&v), None);
        for f in ["voice/speech/model.onnx", "models/a.gguf", "pairing.key", "imported.json"] {
            assert!(p.data.join(f).exists(), "{f}");
        }
        assert!(keys::Vault::get(&v, "pairing").unwrap().is_some());
    }

    #[test]
    fn the_old_key_goes_only_once_it_has_moved() {
        let (p, v) = old_data();
        key_moved(&v, &p.data, "monk.web.key.exa", "another-key");
        key_moved(&v, &p.data, "monk.web.key.tavily", "test-key");
        assert_eq!(crate::old_key(&v).as_deref(), Some("test-key"));
        key_moved(&v, &p.data, "monk.web.key.exa", "test-key");
        assert_eq!(crate::old_key(&v), None);
    }
}
