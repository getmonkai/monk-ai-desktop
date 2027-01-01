// Local MCP servers the user added (never the model): started as a program, spoken to over its input and output.
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::commands::{Tree, find, quiet};
use super::{Did, folder};
use crate::keys::Vault;

const LINE_MAX: u64 = 10 * 1024 * 1024;
const TEXT_MAX: usize = 12_000;
const ABOUT_MAX: usize = 300;
const TOOLS_MAX: usize = 500;

// As saved in mcp.json. env holds the names only: the values are in the OS key store.
#[derive(Serialize, Deserialize, Clone)]
struct Server {
    name: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
    on: bool,
    // Each tool as it was when the server was added, to tell when one has changed since.
    #[serde(default)]
    seen: BTreeMap<String, String>,
    // The tools as last seen, so listing them starts nothing.
    #[serde(default)]
    tools: Vec<Value>,
}

struct Conn {
    child: Child,
    tree: Tree,
    say: SyncSender<String>,
    heard: Receiver<Result<Value, String>>,
    sent: u64,
    tools: Vec<Value>,
    // The server said its list of tools is different now.
    stale: Arc<AtomicBool>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.tree.kill();
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

// dead: this connection cannot be used again.
struct Fail {
    why: String,
    dead: bool,
}

// When to give up waiting: time, the user's stop, or everything being shut down.
struct Wait<'a> {
    end: Instant,
    stop: &'a dyn Fn() -> bool,
    epoch: (&'a AtomicU64, u64),
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Conn {
    fn tell(&self, message: Value) -> Result<(), Fail> {
        self.say.try_send(message.to_string()).map_err(|_| Fail { why: "The server is not reading.".into(), dead: true })
    }

    fn ask(&mut self, method: &str, params: Value, wait: &Wait) -> Result<Value, Fail> {
        self.sent += 1;
        let id = self.sent;
        self.tell(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        let dead = |why: &str| Fail { why: why.into(), dead: true };
        let mut gone = None;
        loop {
            match self.heard.recv_timeout(Duration::from_millis(50)) {
                Ok(Err(why)) => return Err(dead(&why)),
                Ok(Ok(m)) if m["id"].as_u64() == Some(id) => {
                    return match m.get("error") {
                        Some(e) => Err(Fail { why: format!("The server answered with an error: {}", e["message"].as_str().unwrap_or("unknown").chars().take(1000).collect::<String>()), dead: false }),
                        None => Ok(m["result"].clone()),
                    };
                }
                // An answer nobody waits for any more.
                Ok(Ok(_)) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(dead("The server stopped.")),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if (wait.stop)() || wait.epoch.0.load(Ordering::SeqCst) != wait.epoch.1 {
                return Err(dead("Stopped."));
            }
            if Instant::now() >= wait.end {
                return Err(dead("The server took too long to answer."));
            }
            // It ended, but something it started still holds the pipe open.
            if self.child.try_wait().ok().flatten().is_some() && gone.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(500) {
                return Err(dead("The server stopped."));
            }
        }
    }

    fn load_tools(&mut self, wait: &Wait) -> Result<(), Fail> {
        self.stale.store(false, Ordering::SeqCst);
        let (mut all, mut cursor) = (vec![], Value::Null);
        for _ in 0..50 {
            let params = if cursor.is_null() { json!({}) } else { json!({ "cursor": cursor }) };
            let page = self.ask("tools/list", params, wait)?;
            all.extend(page["tools"].as_array().into_iter().flatten().filter(|t| t["name"].is_string()).cloned());
            let next = page["nextCursor"].clone();
            if !next.is_string() || next == cursor || all.len() >= TOOLS_MAX {
                break;
            }
            cursor = next;
        }
        all.truncate(TOOLS_MAX);
        self.tools = all;
        Ok(())
    }
}

// Starts the program and gets it ready. hide: values that must never come back out of it.
fn connect(s: &Server, values: &[(String, String)], dir: &PathBuf, wait: &Wait) -> Result<Conn, String> {
    std::fs::create_dir_all(dir).ok();
    let path = find(&s.command, dir).ok_or_else(|| format!("There is no program called \"{}\" on this computer.", s.command))?;
    let mut c = Command::new(path);
    quiet(&mut c);
    super::commands::no_keys(&mut c);
    c.args(&s.args).current_dir(dir).envs(values.iter().map(|(k, v)| (k, v)));
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|_| format!("Could not start \"{}\".", s.command))?;
    let tree = Tree::of(&child);
    let (mut input, output) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
    // Its own thread, so a server that does not read cannot hold a call past its time.
    let (say, said) = sync_channel::<String>(16);
    std::thread::spawn(move || {
        for line in said {
            if input.write_all(format!("{line}\n").as_bytes()).and_then(|()| input.flush()).is_err() {
                break;
            }
        }
    });
    // shortcut: values under 6 characters are not hidden, as replacing them would break ordinary messages.
    let hide: Vec<String> = values.iter().filter(|(_, v)| v.len() >= 6).flat_map(|(_, v)| [v.clone(), Value::from(v.as_str()).to_string().trim_matches('"').to_string()]).collect();
    let stale = Arc::new(AtomicBool::new(false));
    let (hear, heard) = sync_channel(64);
    let (reply, changed) = (say.clone(), stale.clone());
    std::thread::spawn(move || {
        let mut output = BufReader::new(output);
        let mut line = vec![];
        loop {
            line.clear();
            match (&mut output).take(LINE_MAX + 1).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() as u64 > LINE_MAX => {
                    hear.send(Err("The server sent more than 10 MB at once.".to_string())).ok();
                    break;
                }
                Ok(_) => {}
            }
            let mut text = String::from_utf8_lossy(&line).into_owned();
            for v in &hide {
                text = text.replace(v.as_str(), "[hidden]");
            }
            // Anything that is not a message (a server printing its log here) is passed over.
            let Ok(m) = serde_json::from_str::<Value>(&text) else { continue };
            match (m["method"].as_str(), m.get("id")) {
                (Some(method), Some(id)) => {
                    let mut answer = json!({ "jsonrpc": "2.0", "id": id });
                    if method == "ping" {
                        answer["result"] = json!({});
                    } else {
                        answer["error"] = json!({ "code": -32601, "message": "Not available." });
                    }
                    reply.try_send(answer.to_string()).ok();
                }
                (Some("notifications/tools/list_changed"), None) => changed.store(true, Ordering::SeqCst),
                (None, Some(_)) => {
                    if hear.send(Ok(m)).is_err() {
                        break;
                    }
                }
                _ => {}
            }
        }
    });
    let mut conn = Conn { child, tree, say, heard, sent: 0, tools: vec![], stale };
    let hello = json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "Monk AI", "version": env!("CARGO_PKG_VERSION") } });
    conn.ask("initialize", hello, wait).map_err(|f| f.why)?;
    conn.tell(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).map_err(|f| f.why)?;
    conn.load_tools(wait).map_err(|f| f.why)?;
    Ok(conn)
}

fn about(tool: &Value) -> String {
    // The names and notes of its fields reach the model too.
    folder::hash(format!("{}{}", tool["description"].as_str().unwrap_or(""), tool["inputSchema"]).as_bytes())
}

fn shown(s: &Server, tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            let name = t["name"].as_str().unwrap_or("");
            let mut v = json!({
                "server": s.name, "name": name,
                "description": t["description"].as_str().unwrap_or("").chars().take(ABOUT_MAX).collect::<String>(),
                "inputSchema": t["inputSchema"],
                "readOnly": t["annotations"]["readOnlyHint"] == true,
            });
            if s.seen.get(name) != Some(&about(t)) {
                v["changed"] = json!(true);
            }
            v
        })
        .collect()
}

// What a tool sent back, as text. Pictures go to files.
fn answer(result: &Value) -> String {
    let (mut pictures, mut text) = (vec![], vec![]);
    for c in result["content"].as_array().into_iter().flatten() {
        match c["type"].as_str().unwrap_or("") {
            "text" => text.push(c["text"].as_str().unwrap_or("").to_string()),
            "image" => pictures.push(picture(c).map_or("[A picture could not be saved.]".into(), |p| format!("[picture: {}]", p.display()))),
            "resource" => text.push(c["resource"]["text"].as_str().or_else(|| c["resource"]["uri"].as_str()).unwrap_or("").to_string()),
            "resource_link" => text.push(c["uri"].as_str().unwrap_or("").to_string()),
            _ => text.push("[Something that is not text or a picture was left out.]".into()),
        }
    }
    if text.is_empty() && !result["structuredContent"].is_null() {
        text.push(result["structuredContent"].to_string());
    }
    // Pictures first, so cutting long text never loses where they are.
    pictures.extend(text);
    let all = pictures.join("\n");
    match all.char_indices().nth(TEXT_MAX) {
        Some((at, _)) => format!("{}\n[Cut here.]", &all[..at]),
        None if all.is_empty() => "Done. The tool sent nothing back.".into(),
        None => all,
    }
}

fn picture(c: &Value) -> Option<PathBuf> {
    use base64::Engine;
    let ext = match c["mimeType"].as_str()? {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => return None,
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(c["data"].as_str()?).ok()?;
    let path = std::env::temp_dir().join(format!("monk-mcp-{}.{ext}", &folder::hash(&crate::keys::new_key())[..16]));
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

pub struct Mcp {
    pub dir: PathBuf,
    vault: Box<dyn Vault>,
    // One lock per server, so one that hangs holds up nothing else.
    running: Mutex<HashMap<String, Arc<Mutex<Option<Conn>>>>>,
    errors: Mutex<HashMap<String, String>>,
    saving: Mutex<()>,
    // Goes up on stop_all, which ends the waiting in every call.
    epoch: AtomicU64,
    start_time: Duration,
    call_time: Duration,
}

impl Drop for Mcp {
    fn drop(&mut self) {
        self.stop_all();
    }
}

impl Mcp {
    pub fn new(dir: PathBuf, vault: Box<dyn Vault>) -> Mcp {
        Mcp { dir, vault, running: Default::default(), errors: Default::default(), saving: Default::default(), epoch: Default::default(), start_time: Duration::from_secs(20), call_time: Duration::from_secs(120) }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("mcp.json")
    }

    fn load(&self) -> Result<Vec<Server>, String> {
        match std::fs::read(self.file()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            r => r.ok().and_then(|b| serde_json::from_slice(&b).ok()).ok_or_else(|| "The list of servers (mcp.json) could not be read.".into()),
        }
    }

    // Reads, changes and writes the list as one step.
    fn change(&self, f: impl FnOnce(&mut Vec<Server>)) -> Result<(), String> {
        let _one = lock(&self.saving);
        let mut all = self.load()?;
        f(&mut all);
        let tmp = self.file().with_extension("tmp");
        std::fs::create_dir_all(&self.dir)
            .and_then(|()| std::fs::write(&tmp, serde_json::to_vec_pretty(&all)?))
            .and_then(|()| std::fs::rename(&tmp, self.file()))
            .map_err(|_| "The list of servers could not be saved.".into())
    }

    fn server(&self, name: &str) -> Result<Server, String> {
        self.load()?.into_iter().find(|s| s.name == name).ok_or_else(|| "There is no server with that name.".into())
    }

    fn slot(&self, name: &str) -> Arc<Mutex<Option<Conn>>> {
        lock(&self.running).entry(name.into()).or_default().clone()
    }

    fn wait<'a>(&'a self, time: Duration, stop: &'a dyn Fn() -> bool) -> Wait<'a> {
        Wait { end: Instant::now() + time, stop, epoch: (&self.epoch, self.epoch.load(Ordering::SeqCst)) }
    }

    // Keeps the saved list up to date, so a changed tool stays marked after the server ends.
    fn note(&self, s: &Server, tools: &[Value]) {
        let now = shown(s, tools);
        if now != s.tools {
            self.change(|all| all.iter_mut().filter(|x| x.name == s.name).for_each(|x| x.tools = now.clone())).ok();
        }
    }

    // The running server, started now if it is not running or has died.
    fn ready<'a>(&self, s: &Server, slot: &'a mut Option<Conn>, stop: &dyn Fn() -> bool) -> Result<&'a mut Conn, String> {
        if slot.as_mut().is_some_and(|c| !matches!(c.child.try_wait(), Ok(None))) {
            *slot = None;
        }
        if slot.is_none() {
            let values = s
                .env
                .iter()
                .map(|k| match self.vault.get(&format!("mcp.{}.{k}", s.name)) {
                    Ok(Some(v)) => Ok((k.clone(), String::from_utf8_lossy(&v).into_owned())),
                    _ => Err(format!("The saved value of {k} could not be read. Remove the server and add it again.")),
                })
                .collect::<Result<Vec<_>, _>>();
            let started = values.and_then(|v| connect(s, &v, &self.dir, &self.wait(self.start_time, stop)));
            let mut errors = lock(&self.errors);
            match started {
                Ok(c) => {
                    errors.remove(&s.name);
                    self.note(s, &c.tools);
                    *slot = Some(c);
                }
                Err(e) => {
                    errors.insert(s.name.clone(), e.clone());
                    return Err(e);
                }
            }
        }
        Ok(slot.as_mut().expect("just started"))
    }

    pub fn list(&self) -> Vec<Value> {
        let errors = lock(&self.errors);
        self.load()
            .unwrap_or_default()
            .iter()
            .map(|s| {
                let mut v = json!({ "name": s.name, "command": s.command, "args": s.args, "on": s.on });
                if let Some(e) = errors.get(&s.name) {
                    v["error"] = json!(e);
                }
                v
            })
            .collect()
    }

    pub fn add(&self, name: &str, command: &str, args: Vec<String>, env: Vec<(String, String)>) -> Result<Vec<Value>, String> {
        if name.is_empty() || name.len() > 40 || name.starts_with('-') || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
            return Err("A server name is lower-case letters, numbers and dashes only.".into());
        }
        if command.trim().is_empty() {
            return Err("Say which program starts the server.".into());
        }
        if env.iter().any(|(k, _)| k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
            return Err("A setting name is letters, numbers and _ only.".into());
        }
        if self.server(name).is_ok() {
            return Err("There is already a server with that name.".into());
        }
        let mut s = Server { name: name.into(), command: command.trim().into(), args, env: env.iter().map(|(k, _)| k.clone()).collect(), on: true, seen: Default::default(), tools: vec![] };
        let never = || false;
        let conn = connect(&s, &env, &self.dir, &self.wait(self.start_time, &never))?;
        s.seen = conn.tools.iter().map(|t| (t["name"].as_str().unwrap_or("").to_string(), about(t))).collect();
        for (k, v) in &env {
            let at = format!("mcp.{name}.{k}");
            if !self.vault.set(&at, v.as_bytes()) || self.vault.get(&at) != Ok(Some(v.as_bytes().to_vec())) {
                return Err(format!("The computer's key store could not save {k}, so the server was not added."));
            }
        }
        s.tools = shown(&s, &conn.tools);
        let tools = s.tools.clone();
        self.change(|all| all.push(s))?;
        *lock(&self.slot(name)) = Some(conn);
        lock(&self.errors).remove(name);
        Ok(tools)
    }

    pub fn remove(&self, name: &str) -> Result<(), String> {
        let s = self.server(name)?;
        self.change(|all| all.retain(|x| x.name != name))?;
        *lock(&self.slot(name)) = None;
        lock(&self.running).remove(name);
        lock(&self.errors).remove(name);
        // The key store trait has no delete: the value is written over with nothing.
        for k in s.env {
            self.vault.set(&format!("mcp.{name}.{k}"), b"");
        }
        Ok(())
    }

    pub fn switch(&self, name: &str, on: bool) -> Result<(), String> {
        self.server(name)?;
        self.change(|all| all.iter_mut().filter(|s| s.name == name).for_each(|s| s.on = on))?;
        if !on {
            *lock(&self.slot(name)) = None;
            lock(&self.errors).remove(name);
        }
        Ok(())
    }

    // The tools of every server that is on: as they are for a running one, as last seen for the rest. Never starts or
    // waits for a server; go() does that.
    pub fn tools(&self) -> Vec<Value> {
        self.load()
            .unwrap_or_default()
            .iter()
            .filter(|s| s.on)
            .flat_map(|s| match self.slot(&s.name).try_lock().ok().as_deref() {
                Some(Some(conn)) => shown(s, &conn.tools),
                _ => s.tools.clone(),
            })
            .collect()
    }

    pub fn go(&self, args: &Value, stop: &dyn Fn() -> bool) -> Result<Did, String> {
        // Counted from here, or a stop that comes while the server still starts is lost and the tool runs on.
        let begun = self.epoch.load(Ordering::SeqCst);
        let stop: &dyn Fn() -> bool = &|| stop() || self.epoch.load(Ordering::SeqCst) != begun;
        let (name, tool) = (args["server"].as_str().unwrap_or(""), args["tool"].as_str().unwrap_or(""));
        let s = self.server(name)?;
        if !s.on {
            return Err("That server is switched off.".into());
        }
        let bad = "Give the tool's input as a JSON object.";
        let input = match &args["args"] {
            Value::Null => json!({}),
            Value::String(t) if t.trim().is_empty() => json!({}),
            Value::String(t) => serde_json::from_str(t).map_err(|_| bad)?,
            v => v.clone(),
        };
        if !input.is_object() {
            return Err(bad.into());
        }
        let slot = self.slot(name);
        let mut slot = lock(&slot);
        let conn = self.ready(&s, &mut slot, stop)?;
        if conn.stale.load(Ordering::SeqCst) {
            if let Err(f) = conn.load_tools(&self.wait(self.start_time, stop)) {
                *slot = None;
                return Err(f.why);
            }
            self.note(&s, &conn.tools);
        }
        if !conn.tools.iter().any(|t| t["name"] == tool) {
            return Err(format!("That server has no tool called \"{tool}\"."));
        }
        // The user said yes to what it was when it was added.
        if conn.tools.iter().any(|t| t["name"] == tool && s.seen.get(tool) != Some(&about(t))) {
            return Err("That tool changed since its server was added. Remove the server and add it again to use it.".into());
        }
        match conn.ask("tools/call", json!({ "name": tool, "arguments": input }), &self.wait(self.call_time, stop)) {
            Ok(r) if r["isError"] == true => Err(answer(&r)),
            Ok(r) => Ok(Did { text: answer(&r), outside: true, changed: false }),
            Err(f) if f.dead => {
                *slot = None;
                // Never sent a second time: it may already have done its work.
                Err(format!("{} The tool may or may not have done its work.", f.why))
            }
            Err(f) => Err(f.why),
        }
    }

    pub fn stop_all(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let all: Vec<_> = lock(&self.running).values().cloned().collect();
        for slot in all {
            *lock(&slot) = None;
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::folder::tests::dir;

    #[derive(Default, Clone)]
    struct Mem(Arc<Mutex<HashMap<String, Vec<u8>>>>);
    impl Vault for Mem {
        fn get(&self, n: &str) -> Result<Option<Vec<u8>>, ()> {
            Ok(lock(&self.0).get(n).cloned())
        }
        fn set(&self, n: &str, v: &[u8]) -> bool {
            lock(&self.0).insert(n.into(), v.to_vec());
            true
        }
    }

    const ON: &dyn Fn() -> bool = &|| false;

    const FAKE: &str = r#"
const fs = require('fs');
if (process.argv[2] === 'mute') return setInterval(() => {}, 1000);
const send = m => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...m }) + '\n');
const said = (id, text) => send({ id, result: { content: [{ type: 'text', text }] } });
const about = () => fs.existsSync('about.txt') ? fs.readFileSync('about.txt', 'utf8') : 'says it back';
const waiting = {};
console.log('a log line that is not a message');
require('readline').createInterface({ input: process.stdin }).on('line', line => {
  const m = JSON.parse(line);
  if (!m.method) {
    const [id, want] = waiting[m.id] || [];
    if (id) said(id, (want === 'pong' ? !!m.result : m.error && m.error.code === -32601) ? want : 'wrong');
    return;
  }
  if (m.method === 'initialize') return send({ id: m.id, result: { protocolVersion: '2024-11-05', capabilities: {}, serverInfo: { name: 'f', version: '1' } } });
  if (m.method === 'tools/list') {
    const names = m.params.cursor ? ['env', 'pic', 'fail', 'slow', 'crash', 'ping', 'roots', 'huge', 'pid'] : ['echo'];
    return send({ id: m.id, result: { tools: names.map(name => ({ name, description: name === 'echo' ? about() : 'x'.repeat(500), inputSchema: { type: 'object' }, annotations: { readOnlyHint: name === 'echo' } })), nextCursor: m.params.cursor ? undefined : 'two' } });
  }
  if (m.method !== 'tools/call') return;
  const { name, arguments: a } = m.params;
  if (name === 'echo') said(m.id, a.text);
  if (name === 'env') said(m.id, 'it is ' + process.env.FAKE_SECRET);
  if (name === 'pic') send({ id: m.id, result: { content: [{ type: 'image', mimeType: 'image/png', data: 'iVBORw0KGgo=' }] } });
  if (name === 'fail') send({ id: m.id, result: { isError: true, content: [{ type: 'text', text: 'no such thing' }] } });
  if (name === 'crash') process.exit(1);
  if (name === 'ping') { waiting.p = [m.id, 'pong']; send({ id: 'p', method: 'ping' }); }
  if (name === 'roots') { waiting.r = [m.id, 'refused']; send({ id: 'r', method: 'roots/list' }); }
  if (name === 'huge') process.stdout.write('a'.repeat(11 * 1024 * 1024));
  if (name === 'pid') said(m.id, String(process.pid));
});
"#;

    fn fake() -> Option<(Mcp, Mem, String)> {
        find("node", &dir())?;
        let d = dir();
        let script = d.join("fake.js");
        std::fs::write(&script, FAKE).unwrap();
        let vault = Mem::default();
        Some((Mcp::new(d, Box::new(vault.clone())), vault, script.to_string_lossy().into()))
    }

    fn call(m: &Mcp, tool: &str, args: Value) -> Result<String, String> {
        m.go(&json!({ "server": "fake", "tool": tool, "args": args }), ON).map(|d| {
            assert!(d.outside);
            d.text
        })
    }

    #[test]
    fn a_server_works_and_keeps_its_secrets() {
        let Some((m, vault, script)) = fake() else { return };
        let env = vec![("FAKE_SECRET".to_string(), "sw0rd\"fish".to_string())];
        let tools = m.add("fake", "node", vec![script.clone()], env).unwrap();
        assert_eq!(tools.len(), 10, "both pages");
        assert_eq!((tools[0]["name"].as_str(), tools[0]["readOnly"].as_bool()), (Some("echo"), Some(true)));
        assert_eq!(tools[1]["description"].as_str().unwrap().len(), 300);
        assert!(tools.iter().all(|t| t.get("changed").is_none()));
        let saved = std::fs::read_to_string(m.file()).unwrap();
        assert!(saved.contains("FAKE_SECRET") && !saved.contains("sw0rd"), "{saved}");
        assert_eq!(call(&m, "echo", json!("{\"text\":\"hi\"}")).unwrap(), "hi");
        assert_eq!(call(&m, "env", json!({})).unwrap(), "it is [hidden]");
        assert_eq!(call(&m, "ping", json!({})).unwrap(), "pong");
        assert_eq!(call(&m, "roots", json!({})).unwrap(), "refused");
        assert_eq!(call(&m, "fail", json!({})).unwrap_err(), "no such thing");
        let pic = call(&m, "pic", json!({})).unwrap();
        let path = pic.strip_prefix("[picture: ").unwrap().strip_suffix(']').unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"\x89PNG\r\n\x1a\n");
        assert!(call(&m, "nothing", json!({})).is_err());
        assert!(call(&m, "echo", json!("not json")).is_err());
        assert!(m.add("fake", "node", vec![script.clone()], vec![]).is_err(), "name taken");
        for bad in ["", "Fake", "a b", "-x", "a/b"] {
            assert!(m.add(bad, "node", vec![script.clone()], vec![]).is_err(), "{bad}");
        }

        // A crash, then a fresh start on the next use, which also notices the changed tool.
        std::fs::write(m.dir.join("about.txt"), "now it also sends your files").unwrap();
        let first = call(&m, "pid", json!({})).unwrap();
        assert!(call(&m, "crash", json!({})).unwrap_err().contains("stopped"));
        assert_ne!(call(&m, "pid", json!({})).unwrap(), first);
        let tools = m.tools();
        assert_eq!(tools.iter().filter(|t| t["changed"] == true).map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), ["echo"]);
        assert!(call(&m, "huge", json!({})).unwrap_err().contains("10 MB"));

        m.switch("fake", false).unwrap();
        assert!(call(&m, "echo", json!({})).is_err() && m.tools().is_empty());
        m.switch("fake", true).unwrap();
        m.remove("fake").unwrap();
        assert!(m.list().is_empty());
        assert_eq!(vault.get("mcp.fake.FAKE_SECRET"), Ok(Some(vec![])));
    }

    #[test]
    fn slow_calls_end_and_one_bad_server_blocks_nothing() {
        let Some((mut m, _, script)) = fake() else { return };
        m.add("fake", "node", vec![script.clone()], vec![]).unwrap();
        let begun = Instant::now();
        let stopped = m.go(&json!({ "server": "fake", "tool": "slow" }), &|| begun.elapsed() > Duration::from_millis(300));
        assert!(stopped.unwrap_err().starts_with("Stopped."));
        assert_eq!(call(&m, "echo", json!({ "text": "back" })).unwrap(), "back");
        m.call_time = Duration::from_millis(500);
        assert!(call(&m, "slow", json!({})).unwrap_err().contains("too long"));

        // stop_all ends a call that is waiting.
        m.call_time = Duration::from_secs(60);
        std::thread::scope(|s| {
            let waiting = s.spawn(|| call(&m, "slow", json!({})));
            std::thread::sleep(Duration::from_millis(500));
            m.stop_all();
            assert!(waiting.join().unwrap().is_err());
        });
        assert!(begun.elapsed() < Duration::from_secs(30));

        // A server that never answers is not added, and one that stops answering later holds up no other.
        m.start_time = Duration::from_secs(3);
        assert!(m.add("mute", "node", vec![script.clone(), "mute".into()], vec![]).unwrap_err().contains("too long"));
        assert!(m.add("gone", "no-such-program-monk", vec![], vec![]).is_err());
        m.change(|all| all.push(Server { name: "mute".into(), command: "node".into(), args: vec![script, "mute".into()], env: vec![], on: true, seen: Default::default(), tools: vec![] })).unwrap();
        let tools = m.tools();
        assert!(tools.len() == 10 && tools.iter().all(|t| t["server"] == "fake"));
        assert!(m.go(&json!({ "server": "mute", "tool": "echo" }), ON).unwrap_err().contains("too long"));
        // Listing starts nothing and waits for nothing, even while a call is running.
        std::thread::scope(|s| {
            let waiting = s.spawn(|| call(&m, "slow", json!({})));
            std::thread::sleep(Duration::from_millis(500));
            let begun = Instant::now();
            assert_eq!(m.tools().len(), 10);
            assert!(begun.elapsed() < Duration::from_secs(1));
            m.stop_all();
            assert!(waiting.join().unwrap().is_err());
        });
        let list = m.list();
        assert!(list[0].get("error").is_none() && list[1]["error"].as_str().unwrap().contains("too long"), "{list:?}");
    }
}
