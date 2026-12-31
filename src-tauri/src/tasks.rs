// Phone-asked computer tasks (op "task"): find a file, open it, or send it to the phone. Only files under the user's
// Documents, Desktop, Downloads and Pictures; hidden folders are skipped. The text is only ever a search, never run.
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use base64::Engine;
use serde_json::{Value, json};

const MAX_HITS: usize = 20;
const MAX_DEPTH: usize = 6;
const MAX_SEEN: usize = 50_000;
pub const MAX_SEND: u64 = 25 * 1024 * 1024;
const SKIP: [&str; 4] = ["node_modules", "AppData", "Library", "$RECYCLE.BIN"];

pub fn roots() -> Vec<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from);
    let Some(home) = home else { return vec![] };
    let mut out: Vec<PathBuf> = ["Documents", "Desktop", "Downloads", "Pictures"].iter().map(|d| home.join(d)).collect();
    // OneDrive moves Documents and Desktop on many Windows PCs.
    for d in ["Documents", "Desktop", "Pictures"] {
        out.push(home.join("OneDrive").join(d));
    }
    out.into_iter().filter(|p| p.is_dir()).collect()
}

fn hidden(name: &str) -> bool {
    name.starts_with('.') || SKIP.contains(&name)
}

// True when `p` is inside one of `roots` with no hidden folder on the way.
pub fn allowed(p: &Path, roots: &[PathBuf]) -> bool {
    let Ok(real) = p.canonicalize() else { return false };
    roots.iter().filter_map(|r| r.canonicalize().ok()).any(|r| {
        real.strip_prefix(&r).is_ok_and(|rest| rest.components().all(|c| !hidden(&c.as_os_str().to_string_lossy())))
    })
}

// Files whose name holds every word of `query`, newest first.
pub fn find(query: &str, roots: &[PathBuf]) -> Vec<PathBuf> {
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
    if words.is_empty() {
        return vec![];
    }
    let mut hits: Vec<(SystemTime, PathBuf)> = vec![];
    let mut seen = 0;
    let mut stack: Vec<(PathBuf, usize)> = roots.iter().map(|r| (r.clone(), 0)).collect();
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            seen += 1;
            if seen > MAX_SEEN {
                break;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if hidden(&name) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth < MAX_DEPTH {
                    stack.push((e.path(), depth + 1));
                }
            } else if ft.is_file() && words.iter().all(|w| name.to_lowercase().contains(w)) {
                let m = e.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                hits.push((m, e.path()));
            }
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0));
    hits.into_iter().take(MAX_HITS).map(|(_, p)| p).collect()
}

// One reply line for the phone.
pub fn run(job: &str, text: &str, roots: &[PathBuf]) -> Value {
    let hits = find(text, roots);
    let names = |h: &[PathBuf]| h.iter().map(|p| p.display().to_string()).collect::<Vec<_>>();
    if job == "find" {
        return json!({ "found": names(&hits) });
    }
    let Some(first) = hits.first().filter(|p| allowed(p, roots)) else {
        return json!({ "error": format!("No file named like \"{text}\" in Documents, Desktop, Downloads or Pictures.") });
    };
    match job {
        "open" => match tauri_plugin_opener::open_path(first, None::<&str>) {
            Ok(()) => json!({ "opened": first.display().to_string() }),
            Err(_) => json!({ "error": "The computer could not open that file." }),
        },
        "send" => {
            let size = first.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
            if size > MAX_SEND {
                return json!({ "error": "That file is over 25 MB, too big to send." });
            }
            match std::fs::read(first) {
                Ok(bytes) => json!({
                    "name": first.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                }),
                Err(_) => json!({ "error": "The computer could not read that file." }),
            }
        }
        _ => json!({ "error": "Unknown computer task." }),
    }
}

// Every phone task arrives here. Vault and command jobs only ever run after the user approved the card on the phone.
pub fn dispatch(body: &Value, data_dir: &Path) -> Value {
    let job = body["job"].as_str().unwrap_or("");
    let text = body["text"].as_str().unwrap_or("");
    match job {
        // The first three are what older phones send, so they stay as they were.
        j @ ("vault.find" | "vault.read" | "vault.append") => {
            let (note, v) = (body["note"].as_str().unwrap_or(""), vault_path(data_dir));
            if let (Some(v), "vault.append", false) = (&v, j, text.trim().is_empty()) {
                if let Err(e) = keep_append(v, note, text, &data_dir.join(HISTORY_DIR)) {
                    return json!({ "error": e });
                }
            }
            vault(j, note, text, v.as_deref())
        }
        j if j.starts_with("vault.") => vault_job(j, body, vault_path(data_dir).as_deref(), &data_dir.join(HISTORY_DIR)),
        "shell" if commands_allowed(data_dir) => shell(text),
        "shell" => json!({ "error": "Commands are off. Turn on \"Allow commands from my phone\" in Monk AI on your computer." }),
        _ => run(job, text, &roots()),
    }
}

// Obsidian vault (owner, 2026-12-17): one folder the user picks in this app. Only .md notes inside it, never in
// hidden folders (.obsidian, .trash). Nothing is ever removed: "trash" moves to .trash, and every write keeps the
// version before it in the app's data folder.
pub const VAULT_FILE: &str = "vault.txt";
// Commands stay off until the user ticks the box in this app: a phone with the pairing key alone cannot run them.
pub const COMMANDS_FILE: &str = "commands-on";
pub fn commands_allowed(data_dir: &Path) -> bool {
    data_dir.join(COMMANDS_FILE).exists()
}
const NOTE_MAX: usize = 4000;
const SCAN_MAX: u64 = 200 * 1024;

pub fn vault_path(data_dir: &Path) -> Option<PathBuf> {
    let p = PathBuf::from(std::fs::read_to_string(data_dir.join(VAULT_FILE)).ok()?.trim());
    p.is_dir().then_some(p)
}

fn notes(vault: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![(vault.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if hidden(&name) || out.len() >= MAX_SEEN {
                continue;
            }
            if ft.is_dir() && depth < MAX_DEPTH * 2 {
                stack.push((e.path(), depth + 1));
            } else if ft.is_file() && name.to_lowercase().ends_with(".md") {
                out.push(e.path());
            }
        }
    }
    out
}

fn stem(p: &Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn rel(vault: &Path, p: &Path) -> String {
    p.strip_prefix(vault).unwrap_or(p).with_extension("").to_string_lossy().replace('\\', "/")
}

fn words(q: &str) -> Vec<String> {
    q.to_lowercase().split_whitespace().map(String::from).collect()
}

// The note named `name`: the exact name first, else the shortest name holding every word.
fn best_note(vault: &Path, name: &str) -> Option<PathBuf> {
    let want = name.trim().trim_end_matches(".md").to_lowercase();
    let want = want.rsplit('/').next().unwrap_or(&want).to_string();
    let all = notes(vault);
    if let Some(p) = all.iter().find(|p| stem(p) == want) {
        return Some(p.clone());
    }
    let w = words(&want);
    if w.is_empty() {
        return None;
    }
    all.into_iter().filter(|p| w.iter().all(|x| stem(p).contains(x))).min_by_key(|p| stem(p).len())
}

fn safe_name(name: &str) -> String {
    let n: String = name.trim().trim_end_matches(".md").chars().filter(|c| !"\\/:*?\"<>|".contains(*c) && !c.is_control()).take(80).collect();
    n.trim().trim_start_matches('.').trim().to_string()
}

pub fn vault(job: &str, note: &str, text: &str, vault: Option<&Path>) -> Value {
    let Some(v) = vault else {
        return json!({ "error": "Choose your Obsidian vault folder in Monk AI on your computer first." });
    };
    let inside = |p: &Path| allowed(p, &[v.to_path_buf()]);
    match job {
        "vault.find" => {
            // Ranked: a word in the note's name counts 3, in its text 1; words under 3 letters are skipped.
            let w: Vec<String> = words(&format!("{note} {text}")).into_iter().filter(|x| x.chars().count() >= 3).collect();
            if w.is_empty() {
                return json!({ "found": [] });
            }
            let mut hits: Vec<(usize, SystemTime, PathBuf)> = notes(v)
                .into_iter()
                .filter_map(|p| {
                    let n = stem(&p);
                    let body = if p.metadata().map(|m| m.len() <= SCAN_MAX).unwrap_or(false) { std::fs::read_to_string(&p).unwrap_or_default().to_lowercase() } else { String::new() };
                    let score: usize = w.iter().map(|x| if n.contains(x.as_str()) { 3 } else if body.contains(x.as_str()) { 1 } else { 0 }).sum();
                    (score > 0).then(|| (score, p.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH), p))
                })
                .collect();
            hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
            json!({ "found": hits.iter().take(10).map(|(_, _, p)| rel(v, p)).collect::<Vec<_>>() })
        }
        "vault.read" => match best_note(v, note).filter(|p| inside(p)) {
            Some(p) => match std::fs::read_to_string(&p) {
                Ok(t) => json!({ "note": rel(v, &p), "text": t.chars().take(NOTE_MAX).collect::<String>() }),
                Err(_) => json!({ "error": "The computer could not read that note." }),
            },
            None => json!({ "error": format!("No note named like \"{note}\" in your vault.") }),
        },
        "vault.append" => {
            if text.trim().is_empty() {
                return json!({ "error": "Nothing to add." });
            }
            let Some((path, created)) = append_target(v, note) else {
                return json!({ "error": "The note needs a name." });
            };
            let before = std::fs::read_to_string(&path).unwrap_or_default();
            let sep = if before.is_empty() || before.ends_with('\n') { "" } else { "\n" };
            let res = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| {
                use std::io::Write;
                write!(f, "{sep}{}\n", text.trim_end())
            });
            match res {
                Ok(()) => json!({ "appended": rel(v, &path), "created": created }),
                Err(_) => json!({ "error": "The computer could not write that note." }),
            }
        }
        _ => json!({ "error": "Unknown vault task." }),
    }
}

fn append_target(v: &Path, note: &str) -> Option<(PathBuf, bool)> {
    if let Some(p) = best_note(v, note).filter(|p| allowed(p, &[v.to_path_buf()])) {
        return Some((p, false));
    }
    let n = safe_name(note);
    (!n.is_empty()).then(|| (v.join(format!("{n}.md")), true))
}

// The backup for an old phone's append. A note that cannot be read is left to the append, which only adds to it.
fn keep_append(v: &Path, note: &str, text: &str, history: &Path) -> Result<(), String> {
    let Some((path, created)) = append_target(v, note) else { return Ok(()) };
    let before = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) if created => String::new(),
        Err(_) => return Ok(()),
    };
    let sep = if before.is_empty() || before.ends_with('\n') { "" } else { "\n" };
    let after = format!("{before}{sep}{}\n", text.trim_end());
    keep(history, v, &[Change { path: full_rel(v, &path), before: (!created).then_some(before), after: Some(hash(&after)) }]).map(drop)
}

// The full vault jobs (owner, 2026-12-31: "the same obsidian capabilities" as Claude Code). A write sent with dry: true
// only says what it would do, for the approval card and the model. Errors are written for the model to act on.
pub const HISTORY_DIR: &str = "vault-history";
const HISTORY_MAX: usize = 200;
const SEARCH_HITS: usize = 8;
const HIT_LINES: usize = 2;
const LINE_SHOWN: usize = 140;
const READ_LINES: usize = 80;
const READ_CHARS: usize = 2500;
const LISTED: usize = 100;

// One file of one write: what was there (None: nothing), and the hash of what Monk left there (None: nothing).
struct Change {
    path: String,
    before: Option<String>,
    after: Option<String>,
}

// FNV-1a, sent as text: a 64-bit number would lose digits in JavaScript.
fn hash(text: &str) -> String {
    format!("{:016x}", text.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)))
}

fn full_rel(v: &Path, p: &Path) -> String {
    p.strip_prefix(v).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

fn history_files(history: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(history).map(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect()).unwrap_or_default();
    out.sort();
    out
}

// Saved before the write: no copy, no write. One file per write, so a rename that touched many notes is undone whole.
// Returns the id vault.undo takes. By time, so an id is never used again after an undo.
fn keep(history: &Path, v: &Path, changes: &[Change]) -> Result<String, String> {
    let old = history_files(history);
    let last = old.last().and_then(|p| p.file_stem()?.to_str()?.parse::<u64>().ok()).unwrap_or(0);
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let next = format!("{:015}", now.max(last + 1));
    let list: Vec<Value> = changes.iter().map(|c| json!({ "path": c.path, "before": c.before, "after": c.after })).collect();
    std::fs::create_dir_all(history)
        .and_then(|()| std::fs::write(history.join(format!("{next}.json")), json!({ "vault": v.display().to_string(), "changes": list }).to_string()))
        .map_err(|_| "The computer could not save a copy of the earlier version, so nothing was changed.".to_string())?;
    for p in old.iter().take((old.len() + 1).saturating_sub(HISTORY_MAX)) {
        std::fs::remove_file(p).ok();
    }
    Ok(next)
}

// Temp file then rename, so a note is never left half written. The temp name is hidden, so Obsidian skips it.
fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_file_name(format!(".monk-tmp-{}", std::process::id()));
    std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path)).map_err(|_| {
        std::fs::remove_file(&tmp).ok();
        "The computer could not write that note.".to_string()
    })
}

// Never an empty string for a note that cannot be read: writing after that would wipe it.
fn read_note(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|_| "The computer could not read that note as text, so it was left alone.".to_string())
}

// The note named by its path in the vault or by its title. Only notes found by walking the vault can match, so a
// name can never point outside it. More than one match is returned, never guessed. loose (reading): words in the title.
fn resolve(v: &Path, name: &str, loose: bool) -> Result<PathBuf, String> {
    let want = name.trim().trim_start_matches("[[").trim_end_matches("]]").replace('\\', "/").to_lowercase();
    let want = want.trim_matches('/').trim_end_matches(".md");
    let all: Vec<PathBuf> = notes(v).into_iter().filter(|p| allowed(p, &[v.to_path_buf()])).collect();
    if let Some(p) = all.iter().find(|p| rel(v, p).to_lowercase() == want) {
        return Ok(p.clone());
    }
    let mut hits: Vec<&PathBuf> = all.iter().filter(|p| !want.contains('/') && stem(p) == want).collect();
    let w = words(want);
    if hits.is_empty() && loose && !want.contains('/') && !w.is_empty() {
        hits = all.iter().filter(|p| w.iter().all(|x| stem(p).contains(x))).collect();
    }
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => Err(format!("No note named \"{name}\" in the vault. Search the vault to find its exact name.")),
        _ => {
            let mut c: Vec<String> = hits.iter().take(8).map(|p| rel(v, p)).collect();
            c.sort();
            Err(format!("\"{name}\" matches more than one note: {}. Use one of these paths.", c.join(", ")))
        }
    }
}

// Where a new or moved note may go: plain parts only, and the nearest folder that exists must be inside the vault.
fn new_path(v: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim().replace('\\', "/");
    let name = name.strip_suffix(".md").unwrap_or(&name);
    let bad = |part: &str| {
        let upper = part.split('.').next().unwrap_or("").to_uppercase();
        let device = ["CON", "PRN", "AUX", "NUL"].contains(&upper.as_str()) || (upper.len() == 4 && (upper.starts_with("COM") || upper.starts_with("LPT")));
        part.is_empty() || part != part.trim() || hidden(part) || part.ends_with('.') || device || part.chars().any(|c| ":*?\"<>|#^[]".contains(c) || c.is_control())
    };
    if name.is_empty() || name.chars().count() > 200 || name.split('/').any(bad) {
        return Err(format!("\"{name}\" cannot be a note name. Use letters, numbers and spaces, with / only between folders."));
    }
    contained(v, &format!("{name}.md"))
}

// A path under the vault whose nearest existing folder really is inside it, also when the file does not exist yet.
fn contained(v: &Path, rel: &str) -> Result<PathBuf, String> {
    let no = || "That folder is not inside the vault.".to_string();
    if rel.split('/').any(|p| p.is_empty() || hidden(p) || p.contains(':') || p.contains('\\')) {
        return Err(no());
    }
    let path = v.join(rel);
    let near = path.ancestors().skip(1).find(|a| a.symlink_metadata().is_ok());
    if !near.is_some_and(|a| a.is_dir() && allowed(a, &[v.to_path_buf()])) {
        return Err(no());
    }
    Ok(path)
}

fn to_trash(v: &Path, p: &Path) -> Result<(), String> {
    let no = || "The computer could not move that note to the trash.".to_string();
    let dir = v.join(".trash");
    std::fs::create_dir_all(&dir).map_err(|_| no())?;
    if !dir.canonicalize().ok().zip(v.canonicalize().ok()).is_some_and(|(d, v)| d.starts_with(v)) {
        return Err(no());
    }
    let name = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let free = (0..1000).map(|n| dir.join(if n == 0 { format!("{name}.md") } else { format!("{name} {n}.md") })).find(|p| !p.exists()).ok_or_else(no)?;
    std::fs::rename(p, free).map_err(|_| no())
}

// The lines of a note that are not code: (byte offset, line, which bytes are inside `code`).
fn prose(text: &str) -> Vec<(usize, &str, Vec<bool>)> {
    let mut out = vec![];
    let (mut at, mut fence) = (0, false);
    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            fence = !fence;
        } else if !fence {
            let mut code = false;
            let mask = line.bytes().map(|b| {
                code ^= b == b'`';
                code
            });
            out.push((start, line, mask.collect()));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).to_string()
}

struct Link {
    at: std::ops::Range<usize>, // only the target, so a rewrite keeps #heading, ^block, |alias and !embed
    target: String,
    md: bool,
}

fn links(text: &str) -> Vec<Link> {
    let mut out = vec![];
    for (start, line, code) in prose(text) {
        for (i, _) in line.match_indices("[[") {
            let Some(len) = line[i + 2..].find("]]").filter(|_| !code[i]) else { continue };
            let inner = &line[i + 2..i + 2 + len];
            let t = inner[..inner.find(['#', '|', '^']).unwrap_or(len)].trim_end_matches('\\').trim_end();
            let lead = t.len() - t.trim_start().len();
            if !t.trim().is_empty() {
                out.push(Link { at: start + i + 2 + lead..start + i + 2 + t.len(), target: t.trim().to_string(), md: false });
            }
        }
        for (i, _) in line.match_indices("](") {
            if code[i] {
                continue;
            }
            let mut from = i + 2;
            let rest = &line[from..];
            let end = if rest.starts_with('<') {
                from += 1;
                rest[1..].find('>').unwrap_or(0)
            } else {
                let mut depth = 0;
                rest.char_indices()
                    .find(|&(j, c)| {
                        depth += i32::from(c == '(') - i32::from(c == ')');
                        depth < 0 || c == '\n' || rest[j..].starts_with(" \"")
                    })
                    .map_or(0, |(j, _)| j)
            };
            let dest = &line[from..from + end];
            let dest = &dest[..dest.find('#').unwrap_or(dest.len())];
            let target = percent_decode(dest);
            if !dest.contains("://") && !dest.starts_with("mailto:") && target.to_lowercase().ends_with(".md") {
                out.push(Link { at: start + from..start + from + dest.len(), target, md: true });
            }
        }
    }
    out.sort_by_key(|l| l.at.start);
    out
}

fn folder(rel: &str) -> &str {
    rel.rfind('/').map_or("", |i| &rel[..i])
}

// Which note a link means, as Obsidian does: a full path, else the title (same folder first, then the shortest path).
fn link_to(all: &[String], from: &str, l: &Link) -> Option<usize> {
    let t = l.target.replace('\\', "/").to_lowercase();
    let t = t.strip_suffix(".md").unwrap_or(&t);
    let low: Vec<String> = all.iter().map(|a| a.to_lowercase()).collect();
    let here = folder(from).to_lowercase();
    if l.md {
        let mut parts: Vec<&str> = here.split('/').filter(|p| !p.is_empty()).collect();
        for p in t.split('/') {
            match p {
                "." => {}
                ".." => {
                    parts.pop();
                }
                p => parts.push(p),
            }
        }
        if let Some(i) = low.iter().position(|a| *a == parts.join("/")) {
            return Some(i);
        }
    }
    let t = t.trim_start_matches('/');
    if let Some(i) = low.iter().position(|a| a == t) {
        return Some(i);
    }
    let tail = format!("/{t}");
    let named = |a: &str| if t.contains('/') { a.ends_with(&tail) } else { a.rsplit('/').next() == Some(t) };
    (0..low.len()).filter(|&i| named(&low[i])).min_by_key(|&i| (folder(&low[i]) != here, low[i].len()))
}

fn front_matter(text: &str) -> (Vec<(String, String)>, &str) {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.split_inclusive('\n');
    if lines.next().map(str::trim_end) != Some("---") {
        return (vec![], text);
    }
    let mut at = text.find('\n').map_or(text.len(), |i| i + 1);
    let mut props: Vec<(String, String)> = vec![];
    for line in lines {
        at += line.len();
        let l = line.trim_end();
        if l == "---" {
            return (props, &text[at..]);
        }
        if let Some(item) = l.trim_start().strip_prefix("- ") {
            if let Some((_, v)) = props.last_mut() {
                if !v.is_empty() {
                    v.push_str(", ");
                }
                v.push_str(item.trim().trim_matches(['"', '\'']));
            }
        } else if let Some((k, v)) = l.split_once(':') {
            props.push((k.trim().to_string(), v.trim().trim_matches(['[', ']', '"', '\'']).to_string()));
        }
    }
    (vec![], text) // never closed: not front matter
}

fn tags(text: &str) -> Vec<String> {
    let (props, body) = front_matter(text);
    let mut out: Vec<String> = props.iter().filter(|(k, _)| k.eq_ignore_ascii_case("tags") || k.eq_ignore_ascii_case("tag")).flat_map(|(_, v)| v.split(',')).map(|t| t.trim().trim_matches(['"', '\'', '#']).to_string()).collect();
    for (_, line, code) in prose(body) {
        for (i, _) in line.match_indices('#') {
            if code[i] || line[..i].chars().next_back().is_some_and(|c| !c.is_whitespace()) {
                continue;
            }
            let tag: String = line[i + 1..].chars().take_while(|c| c.is_alphanumeric() || "_-/".contains(*c)).collect();
            if tag.chars().any(|c| !c.is_ascii_digit()) {
                out.push(tag);
            }
        }
    }
    out.retain(|t| !t.is_empty());
    out.sort();
    out.dedup();
    out
}

// Plain words rank; "exact phrases" and tag:#x must match.
fn search(v: &Path, query: &str) -> Value {
    let (mut words_, mut phrases, mut wanted) = (vec![], vec![], vec![]);
    for (i, part) in query.to_lowercase().split('"').enumerate() {
        if i % 2 == 1 {
            phrases.push(part.trim().to_string());
            continue;
        }
        for w in part.split_whitespace() {
            match w.strip_prefix("tag:").or_else(|| w.starts_with('#').then_some(w)) {
                Some(t) => wanted.push(t.trim_start_matches('#').to_string()),
                None if w.chars().count() >= 2 => words_.push(w.to_string()),
                None => {}
            }
        }
    }
    phrases.retain(|p| !p.is_empty());
    if words_.is_empty() && phrases.is_empty() && wanted.is_empty() {
        return json!({ "hits": [], "total": 0 });
    }
    let mut hits: Vec<(bool, usize, SystemTime, Value)> = vec![];
    for p in notes(v) {
        let name = rel(v, &p).to_lowercase();
        let small = p.metadata().map(|m| m.len() <= SCAN_MAX).unwrap_or(false);
        let text = if small && allowed(&p, &[v.to_path_buf()]) { std::fs::read_to_string(&p).unwrap_or_default() } else { String::new() };
        let low = text.to_lowercase();
        if !phrases.iter().all(|x| name.contains(x.as_str()) || low.contains(x.as_str())) {
            continue;
        }
        if !wanted.is_empty() {
            let has: Vec<String> = tags(&text).iter().map(|t| t.to_lowercase()).collect();
            if !wanted.iter().all(|w| has.iter().any(|t| t == w || t.starts_with(&format!("{w}/")))) {
                continue;
            }
        }
        let score: usize = words_.iter().map(|w| if name.contains(w.as_str()) { 3 } else if low.contains(w.as_str()) { 1 } else { 0 }).sum();
        if score == 0 && !words_.is_empty() {
            continue;
        }
        let every = words_.iter().all(|w| name.contains(w.as_str()) || low.contains(w.as_str()));
        let terms: Vec<String> = words_.iter().chain(&phrases).cloned().chain(wanted.iter().map(|t| format!("#{t}"))).collect();
        let lines: Vec<Value> = text
            .lines()
            .enumerate()
            .filter(|(_, l)| {
                let l = l.to_lowercase();
                terms.iter().any(|t| l.contains(t.as_str()))
            })
            .take(HIT_LINES)
            .map(|(n, l)| json!({ "n": n + 1, "text": l.trim().chars().take(LINE_SHOWN).collect::<String>() }))
            .collect();
        let at = p.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        hits.push((every, score, at, json!({ "note": rel(v, &p), "lines": lines })));
    }
    hits.sort_by(|a, b| (b.0, b.1, b.2).cmp(&(a.0, a.1, a.2)));
    json!({ "total": hits.len(), "hits": hits.into_iter().take(SEARCH_HITS).map(|h| h.3).collect::<Vec<_>>() })
}

fn read_part(v: &Path, p: &Path, offset: usize, limit: usize) -> Result<Value, String> {
    let text = read_note(p)?;
    let all: Vec<&str> = text.trim_start_matches('\u{feff}').lines().collect();
    let from = offset.clamp(1, all.len().max(1));
    let (mut shown, mut to) = (String::new(), from - 1);
    for line in all.iter().skip(from - 1).take(limit.clamp(1, 500)) {
        if to >= from && shown.chars().count() + line.chars().count() >= READ_CHARS {
            break;
        }
        if to >= from {
            shown.push('\n');
        }
        shown.extend(line.chars().take(READ_CHARS));
        to += 1;
    }
    Ok(json!({ "note": rel(v, p), "text": shown, "from": from, "to": to, "total_lines": all.len(), "hash": hash(&text) }))
}

fn list(v: &Path, name: &str) -> Result<Value, String> {
    let want = name.trim().replace('\\', "/");
    let dir = want.split('/').filter(|p| !p.is_empty()).fold(v.to_path_buf(), |d, p| d.join(p));
    if !dir.is_dir() || !allowed(&dir, &[v.to_path_buf()]) {
        return Err(format!("No folder named \"{name}\" in the vault."));
    }
    let (mut folders, mut found) = (vec![], vec![]);
    for e in std::fs::read_dir(&dir).map_err(|_| "The computer could not read that folder.".to_string())?.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        let Ok(ft) = e.file_type() else { continue };
        if !hidden(&n) && ft.is_dir() {
            folders.push(n);
        } else if !hidden(&n) && ft.is_file() && n.to_lowercase().ends_with(".md") {
            found.push(rel(v, &e.path()));
        }
    }
    folders.sort();
    found.sort();
    let total = found.len();
    found.truncate(LISTED);
    Ok(json!({ "folders": folders, "notes": found, "total": total }))
}

fn about(v: &Path, p: &Path) -> Result<Value, String> {
    let all: Vec<(String, PathBuf)> = notes(v).into_iter().filter(|p| allowed(p, &[v.to_path_buf()])).map(|p| (rel(v, &p), p)).collect();
    let names: Vec<String> = all.iter().map(|a| a.0.clone()).collect();
    let me = rel(v, p);
    let text = read_note(p)?;
    let (mut out, mut unresolved, mut back) = (vec![], vec![], vec![]);
    for l in links(&text) {
        match link_to(&names, &me, &l) {
            Some(i) => out.push(names[i].clone()),
            // ![[photo.png]] is a file, not a missing note.
            None if l.target.rsplit_once('.').is_some_and(|(_, e)| ["png", "jpg", "jpeg", "gif", "webp", "svg", "pdf", "mp3", "mp4", "m4a", "canvas"].contains(&e.to_lowercase().as_str())) => {}
            None => unresolved.push(l.target),
        }
    }
    for (name, path) in &all {
        if *name != me && links(&std::fs::read_to_string(path).unwrap_or_default()).iter().any(|l| link_to(&names, name, l).is_some_and(|i| names[i] == me)) {
            back.push(name.clone());
        }
    }
    for list in [&mut out, &mut unresolved, &mut back] {
        list.sort();
        list.dedup();
    }
    let props: serde_json::Map<String, Value> = front_matter(&text).0.into_iter().map(|(k, x)| (k, Value::String(x))).collect();
    Ok(json!({ "note": me, "out": out, "unresolved": unresolved, "back": back, "properties": props, "tags": tags(&text) }))
}

// The model reads notes with < and [WORD] changed (loop.ts plainText), so its copy of the old text is matched the same way.
fn seen_by_model(s: &str) -> Vec<char> {
    let c: Vec<char> = s.chars().collect();
    let word = |i: usize| {
        let from = i + 1 + usize::from(c.get(i + 1) == Some(&'/'));
        let n = c[from.min(c.len())..].iter().take_while(|x| x.is_ascii_uppercase() || **x == '_').count();
        n >= 2 && c.get(from + n) == Some(&']')
    };
    c.iter().enumerate().map(|(i, &x)| if x == '<' { '‹' } else if x == '[' && word(i) { '(' } else { x }).collect()
}

fn unchanged(s: &str) -> String {
    let c: Vec<char> = s.replace('‹', "<").chars().collect();
    let word = |i: usize| {
        let from = i + 1 + usize::from(c.get(i + 1) == Some(&'/'));
        let n = c[from.min(c.len())..].iter().take_while(|x| x.is_ascii_uppercase() || **x == '_').count();
        n >= 2 && c.get(from + n) == Some(&']')
    };
    c.iter().enumerate().map(|(i, &x)| if x == '(' && word(i) { '[' } else { x }).collect()
}

// The new text of the note, the old and new pieces as they are in the file, and how many places changed.
fn edited(text: &str, old: &str, new: &str, all: bool) -> Result<(String, String, String, usize), String> {
    if old.is_empty() {
        return Err("Say which text to replace in old.".to_string());
    }
    // Windows line ends stay as they are.
    let nl = |s: &str| if text.contains("\r\n") { s.replace("\r\n", "\n").replace('\n', "\r\n") } else { s.to_string() };
    let (mut old, mut new) = (nl(old), nl(new));
    if !text.contains(&old) {
        let (hay, needle) = (seen_by_model(text), seen_by_model(&old));
        if let Some(at) = hay.windows(needle.len()).position(|w| w == needle) {
            old = text.chars().skip(at).take(needle.len()).collect();
            new = unchanged(&new);
        }
    }
    let n = text.matches(&old).count();
    if n == 0 {
        return Err("The old text is not in that note. Read the note again and copy the exact text, with the same spaces and line breaks.".to_string());
    }
    if n > 1 && !all {
        return Err(format!("The old text is in that note {n} times. Add the words around the one you mean, or set replace_all."));
    }
    if old == new {
        return Err("The new text is the same as the old text.".to_string());
    }
    Ok((text.replace(&old, &new), old, new, n))
}

struct Rewrite {
    path: PathBuf, // where the note is after the move
    was: String,   // its name before
    before: String,
    after: String,
    links: usize,
}

// Every link that means the old note, pointed at its new place. All worked out before anything is touched.
fn rewrites(v: &Path, old: &Path, new: &Path) -> Result<Vec<Rewrite>, String> {
    let all: Vec<PathBuf> = notes(v).into_iter().filter(|p| allowed(p, &[v.to_path_buf()])).collect();
    let names: Vec<String> = all.iter().map(|p| rel(v, p)).collect();
    let (from, to) = (rel(v, old), rel(v, new));
    let short = |r: &str| r.rsplit('/').next().unwrap_or(r).to_string();
    let title = short(&to);
    let shared = names.iter().any(|n| *n != from && short(n).to_lowercase() == title.to_lowercase());
    let mut out = vec![];
    for (path, name) in all.iter().zip(&names) {
        // No size limit here: a long note left out would keep a broken link.
        let Ok(before) = std::fs::read_to_string(path) else { continue };
        let moved = *name == from;
        let home = if moved { &to } else { name };
        let mut after = before.clone();
        let mut count = 0;
        for l in links(&before).iter().rev() {
            if !link_to(&names, name, l).is_some_and(|i| names[i] == from) {
                continue;
            }
            let was = &before[l.at.clone()];
            let near = folder(home) == folder(&to);
            let mut put = if l.md {
                if near && !was.contains('/') { title.clone() } else { to.clone() }
            } else if was.contains('/') || shared {
                to.clone()
            } else {
                title.clone()
            };
            if l.md || was.to_lowercase().ends_with(".md") {
                put.push_str(".md");
            }
            if l.md {
                put = put.replace('%', "%25").replace(' ', "%20");
            }
            if put != was {
                after.replace_range(l.at.clone(), &put);
                count += 1;
            }
        }
        if moved || count > 0 {
            out.push(Rewrite { path: if moved { new.to_path_buf() } else { path.clone() }, was: name.clone(), before, after, links: count });
        }
    }
    Ok(out)
}

// Undo takes back one write (the last without an id), only while its files are still as Monk left them.
fn undo(v: &Path, history: &Path, id: &str) -> Result<Value, String> {
    let none = || "There is nothing to undo.".to_string();
    let file = match id {
        "" => history_files(history).pop().ok_or_else(none)?,
        id if id.bytes().all(|b| b.is_ascii_digit()) => history.join(format!("{id}.json")),
        _ => return Err(none()),
    };
    let entry: Value = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).ok_or_else(none)?;
    if entry["vault"].as_str() != Some(v.display().to_string().as_str()) {
        return Err(none());
    }
    let mut changes = vec![];
    for c in entry["changes"].as_array().into_iter().flatten() {
        let name = c["path"].as_str().ok_or_else(none)?;
        let path = contained(v, name)?;
        let (before, after) = (c["before"].as_str(), c["after"].as_str());
        let now = if path.exists() { Some(read_note(&path)?) } else { None };
        if now.as_deref().map(hash).as_deref() != after && now.as_deref() != before {
            return Err(format!("\"{name}\" was changed after that, so it was left alone."));
        }
        changes.push((name.to_string(), path, before.map(String::from)));
    }
    // A rename that only changed capitals is one file on Windows: moved back, not trashed.
    let twins: Vec<(PathBuf, PathBuf)> = changes
        .iter()
        .filter(|c| c.2.is_none())
        .filter_map(|c| changes.iter().find(|o| o.2.is_some() && o.0.to_lowercase() == c.0.to_lowercase()).map(|o| (c.1.clone(), o.1.clone())))
        .collect();
    for (new, old) in &twins {
        std::fs::rename(new, old).map_err(|_| "The computer could not undo that.".to_string())?;
    }
    for (_, path, before) in &changes {
        match before {
            Some(t) => {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).ok();
                }
                write_atomic(path, t)?;
            }
            None if path.exists() && !twins.iter().any(|t| t.0 == *path) => to_trash(v, path)?,
            None => {}
        }
    }
    std::fs::remove_file(file).ok();
    Ok(json!({ "done": "Undid the last change to your vault." }))
}

fn job(job: &str, body: &Value, v: &Path, history: &Path) -> Result<Value, String> {
    let s = |k: &str| body[k].as_str().unwrap_or("");
    let (note, text) = (s("note"), s("text"));
    let dry = body["dry"].as_bool().unwrap_or(false);
    // A note to change: named exactly, and still as it was when the caller last saw it.
    let open = || -> Result<(PathBuf, String), String> {
        let p = resolve(v, note, false)?;
        let t = read_note(&p)?;
        match s("hash") {
            h if !h.is_empty() && h != hash(&t) => Err("That note changed since it was read. Read it again first.".to_string()),
            _ => Ok((p, t)),
        }
    };
    let preview = |p: &Path, t: &str| json!({ "note": rel(v, p), "hash": hash(t) });
    match job {
        "vault.info" => Ok(json!({ "vault": v.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default() })),
        "vault.search" => Ok(search(v, &format!("{note} {text}"))),
        "vault.lines" => read_part(v, &resolve(v, note, true)?, body["offset"].as_u64().unwrap_or(1) as usize, body["limit"].as_u64().unwrap_or(READ_LINES as u64) as usize),
        "vault.list" => list(v, note),
        "vault.links" | "vault.props" => about(v, &resolve(v, note, true)?),
        "vault.create" => {
            let p = new_path(v, note)?;
            let name = rel(v, &p);
            if notes(v).iter().any(|n| rel(v, n).to_lowercase() == name.to_lowercase()) {
                return Err(format!("A note \"{name}\" already exists. Add to it or edit it, or pick another name."));
            }
            let t = if text.is_empty() || text.ends_with('\n') { text.to_string() } else { format!("{text}\n") };
            if dry {
                return Ok(json!({ "note": name }));
            }
            let id = keep(history, v, &[Change { path: full_rel(v, &p), before: None, after: Some(hash(&t)) }])?;
            let made = p
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::OpenOptions::new().write(true).create_new(true).open(&p))
                .and_then(|mut f| std::io::Write::write_all(&mut f, t.as_bytes()));
            made.map_err(|_| "The computer could not write that note.".to_string())?;
            Ok(json!({ "note": name, "undo": id, "done": format!("Made the note \"{name}\" in your vault.") }))
        }
        "vault.edit" | "vault.add" => {
            let (p, before) = open()?;
            let name = rel(v, &p);
            let (after, old, new, count, done) = if job == "vault.edit" {
                let (after, old, new, n) = edited(&before, s("old"), text, body["replace_all"].as_bool().unwrap_or(false))?;
                (after, old, new, n, format!("Edited \"{name}\" in your vault."))
            } else {
                if text.trim().is_empty() {
                    return Err("Nothing to add.".to_string());
                }
                let end = if before.contains("\r\n") { "\r\n" } else { "\n" };
                let sep = if before.is_empty() || before.ends_with('\n') { "" } else { end };
                (format!("{before}{sep}{}{end}", text.trim_end()), String::new(), text.to_string(), 1, format!("Added to \"{name}\" in your vault."))
            };
            if dry {
                let mut out = preview(&p, &before);
                (out["old"], out["new"], out["count"]) = (json!(old), json!(new), json!(count));
                return Ok(out);
            }
            let id = keep(history, v, &[Change { path: full_rel(v, &p), before: Some(before), after: Some(hash(&after)) }])?;
            write_atomic(&p, &after)?;
            Ok(json!({ "note": name, "undo": id, "done": done }))
        }
        "vault.rename" => {
            let (p, before) = open()?;
            let wanted = text.trim().replace('\\', "/");
            // A bare name keeps the note in its folder.
            let here = folder(&rel(v, &p)).to_string();
            let wanted = if wanted.contains('/') || here.is_empty() { wanted } else { format!("{here}/{wanted}") };
            let to = new_path(v, &wanted)?;
            let (name, new_name) = (rel(v, &p), rel(v, &to));
            if name == new_name {
                return Err("That is already its name.".to_string());
            }
            if name.to_lowercase() != new_name.to_lowercase() && to.exists() {
                return Err(format!("A note \"{new_name}\" already exists. Pick another name."));
            }
            let all = rewrites(v, &p, &to)?;
            let links: usize = all.iter().map(|r| r.links).sum();
            let changed: Vec<&str> = all.iter().filter(|r| r.links > 0).map(|r| r.was.as_str()).collect();
            if dry {
                let mut out = preview(&p, &before);
                (out["to"], out["links"], out["notes"]) = (json!(new_name), json!(links), json!(changed));
                return Ok(out);
            }
            let mut changes = vec![Change { path: full_rel(v, &p), before: Some(before), after: None }];
            for r in &all {
                let moved = r.was == name;
                changes.push(Change { path: full_rel(v, &r.path), before: (!moved).then(|| r.before.clone()), after: Some(hash(&r.after)) });
            }
            let id = keep(history, v, &changes)?;
            to.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::rename(&p, &to))
                .map_err(|_| "The computer could not rename that note.".to_string())?;
            for r in all.iter().filter(|r| r.links > 0) {
                write_atomic(&r.path, &r.after)?;
            }
            let updated = if links > 0 { format!(" Updated {links} link{}.", if links == 1 { "" } else { "s" }) } else { String::new() };
            Ok(json!({ "note": new_name, "undo": id, "done": format!("Renamed \"{name}\" to \"{new_name}\".{updated}") }))
        }
        "vault.trash" => {
            let (p, before) = open()?;
            let name = rel(v, &p);
            if dry {
                return Ok(preview(&p, &before));
            }
            let id = keep(history, v, &[Change { path: full_rel(v, &p), before: Some(before), after: None }])?;
            to_trash(v, &p)?;
            Ok(json!({ "note": name, "undo": id, "done": format!("Moved \"{name}\" to the trash in your vault.") }))
        }
        "vault.undo" => undo(v, history, s("id")),
        _ => Err("Unknown vault task.".to_string()),
    }
}

pub fn vault_job(name: &str, body: &Value, vault: Option<&Path>, history: &Path) -> Value {
    let Some(v) = vault else {
        return json!({ "error": "Choose your Obsidian vault folder in Monk AI on your computer first." });
    };
    job(name, body, v, history).unwrap_or_else(|e| json!({ "error": e }))
}

// Commands (owner, 2026-12-17: the computer may run commands). The phone shows the exact command on an approve
// card and sends it only after Approve. PowerShell on Windows, sh elsewhere; 60 s at most, the last 4000 characters back.
const SHELL_SECS: u64 = 60;
const OUTPUT_MAX: usize = 4000;

pub fn shell(cmd: &str) -> Value {
    use std::io::Read;
    use std::process::{Command, Stdio};
    if cmd.trim().is_empty() {
        return json!({ "error": "No command." });
    }
    #[cfg(windows)]
    let mut c = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", cmd]).creation_flags(0x0800_0000);
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        c.current_dir(home);
    }
    let Ok(mut child) = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() else {
        return json!({ "error": "The computer could not start that command." });
    };
    let pipe = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut b = vec![];
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut b);
            }
            b
        })
    };
    let out = pipe(child.stdout.take().map(|x| Box::new(x) as Box<dyn Read + Send>));
    let err = pipe(child.stderr.take().map(|x| Box::new(x) as Box<dyn Read + Send>));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(SHELL_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if std::time::Instant::now() < end => std::thread::sleep(std::time::Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let mut text = String::from_utf8_lossy(&out.join().unwrap_or_default()).to_string();
    text.push_str(&String::from_utf8_lossy(&err.join().unwrap_or_default()));
    let n = text.chars().count();
    let tail: String = text.chars().skip(n.saturating_sub(OUTPUT_MAX)).collect();
    match status {
        Some(s) => json!({ "output": tail.trim_end(), "code": s.code() }),
        None => json!({ "error": format!("Stopped after {SHELL_SECS} s."), "output": tail.trim_end() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str) -> (PathBuf, Vec<PathBuf>) {
        let base = std::env::temp_dir().join(format!("monk-tasks-{}-{name}", std::process::id()));
        let docs = base.join("Documents");
        std::fs::create_dir_all(docs.join("Taxes")).unwrap();
        std::fs::create_dir_all(docs.join(".secret")).unwrap();
        std::fs::create_dir_all(base.join("Other")).unwrap();
        std::fs::write(docs.join("Taxes").join("Tax return 2025.pdf"), b"pdf").unwrap();
        std::fs::write(docs.join(".secret").join("tax keys.txt"), b"x").unwrap();
        std::fs::write(base.join("Other").join("tax outside.txt"), b"x").unwrap();
        (base, vec![docs])
    }

    #[test]
    fn finds_by_every_word_and_skips_hidden_folders() {
        let (base, roots) = tree(line!().to_string().as_str());
        let hits = find("TAX 2025", &roots);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].ends_with("Tax return 2025.pdf"));
        assert!(find("tax", &roots).iter().all(|p| !p.to_string_lossy().contains(".secret")));
        assert!(find("   ", &roots).is_empty());
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn refuses_paths_outside_the_folders_or_in_hidden_ones() {
        let (base, roots) = tree(line!().to_string().as_str());
        assert!(allowed(&roots[0].join("Taxes").join("Tax return 2025.pdf"), &roots));
        assert!(!allowed(&base.join("Other").join("tax outside.txt"), &roots));
        assert!(!allowed(&roots[0].join(".secret").join("tax keys.txt"), &roots));
        assert!(!allowed(&roots[0].join("Taxes").join("..").join("..").join("Other").join("tax outside.txt"), &roots));
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn send_returns_the_file_and_missing_files_say_so() {
        let (base, roots) = tree(line!().to_string().as_str());
        let v = run("send", "tax return", &roots);
        assert_eq!(v["name"], "Tax return 2025.pdf");
        assert_eq!(v["data"], "cGRm");
        assert!(run("open", "nothing like this", &roots)["error"].is_string());
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn vault_finds_reads_and_appends_only_inside_the_vault() {
        let base = std::env::temp_dir().join(format!("monk-vault-{}", std::process::id()));
        let v = base.join("Vault");
        std::fs::create_dir_all(v.join("Ideas")).unwrap();
        std::fs::create_dir_all(v.join(".obsidian")).unwrap();
        std::fs::write(v.join("Ideas").join("Monk AI plan.md"), "Phase 2: projects").unwrap();
        std::fs::write(v.join(".obsidian").join("plan secret.md"), "x").unwrap();
        let found = vault("vault.find", "plan", "", Some(&v));
        assert_eq!(found["found"], json!(["Ideas/Monk AI plan"]));
        assert_eq!(vault("vault.find", "", "projects", Some(&v))["found"], json!(["Ideas/Monk AI plan"]));
        assert_eq!(vault("vault.read", "monk ai plan", "", Some(&v))["text"], "Phase 2: projects");
        let a = vault("vault.append", "Monk AI plan", "- add vault", Some(&v));
        assert_eq!(a["created"], false);
        assert_eq!(std::fs::read_to_string(v.join("Ideas").join("Monk AI plan.md")).unwrap(), "Phase 2: projects\n- add vault\n");
        let n = vault("vault.append", "../Groceries", "milk", Some(&v));
        assert_eq!(n["appended"], "Groceries");
        assert!(v.join("Groceries.md").exists() && !base.join("Groceries.md").exists());
        assert!(vault("vault.read", "x", "", None)["error"].is_string());
        std::fs::remove_dir_all(base).ok();
    }

    // A temp vault with a helper that runs a full job against it.
    struct Temp {
        base: PathBuf,
        v: PathBuf,
    }
    impl Temp {
        fn new(name: &str, files: &[(&str, &str)]) -> Temp {
            let base = std::env::temp_dir().join(format!("monk-vaultjob-{}-{name}", std::process::id()));
            std::fs::remove_dir_all(&base).ok();
            let v = base.join("Vault");
            std::fs::create_dir_all(&v).unwrap();
            for (path, text) in files {
                let p = v.join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text).unwrap();
            }
            Temp { base, v }
        }
        fn run(&self, body: Value) -> Value {
            vault_job(body["job"].as_str().unwrap(), &body, Some(&self.v), &self.base.join("history"))
        }
        fn text(&self, path: &str) -> String {
            std::fs::read_to_string(self.v.join(path)).unwrap()
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.base).ok();
        }
    }
    fn error(v: Value) -> String {
        v["error"].as_str().unwrap_or_else(|| panic!("no error in {v}")).to_string()
    }

    #[test]
    fn search_ranks_and_takes_tags_and_phrases() {
        let t = Temp::new("search", &[("Gate.md", "code is 42\nsecond line"), ("Ideas/Garden.md", "---\ntags: [home/yard]\n---\nthe gate needs paint"), ("Old.md", "#work gate"), (".trash/gate x.md", "gate")]);
        let r = t.run(json!({ "job": "vault.search", "text": "gate" }));
        assert_eq!(r["total"], 3);
        assert_eq!(r["hits"][0]["note"], "Gate");
        let r = t.run(json!({ "job": "vault.search", "text": "tag:#home" }));
        assert_eq!(r["hits"][0]["note"], "Ideas/Garden");
        let r = t.run(json!({ "job": "vault.search", "text": "\"needs paint\"" }));
        assert_eq!(r["total"], 1);
        assert_eq!(r["hits"][0]["lines"][0], json!({ "n": 4, "text": "the gate needs paint" }));
    }

    #[test]
    fn reads_long_notes_in_parts_and_lists_folders() {
        let long = (1..=200).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        let t = Temp::new("read", &[("A/Long.md", &long), ("A/B/c.md", "x")]);
        let r = t.run(json!({ "job": "vault.lines", "note": "long" }));
        assert_eq!((r["from"].as_u64(), r["to"].as_u64(), r["total_lines"].as_u64()), (Some(1), Some(80), Some(200)));
        let r = t.run(json!({ "job": "vault.lines", "note": "A/Long", "offset": 199, "limit": 5 }));
        assert_eq!(r["text"], "line 199\nline 200");
        let r = t.run(json!({ "job": "vault.list", "note": "A" }));
        assert_eq!((&r["folders"], &r["notes"]), (&json!(["B"]), &json!(["A/Long"])));
        assert!(t.run(json!({ "job": "vault.list", "note": "../.." }))["error"].is_string());
    }

    #[test]
    fn ambiguous_titles_give_the_paths() {
        let t = Temp::new("ambiguous", &[("A/Plan.md", "a"), ("B/Plan.md", "b")]);
        let e = error(t.run(json!({ "job": "vault.lines", "note": "plan" })));
        assert!(e.contains("A/Plan, B/Plan"), "{e}");
        assert!(error(t.run(json!({ "job": "vault.trash", "note": "Plan" }))).contains("more than one"));
        assert_eq!(t.run(json!({ "job": "vault.lines", "note": "B/Plan" }))["text"], "b");
        // Writing never guesses from a part of a name.
        assert!(error(t.run(json!({ "job": "vault.add", "note": "Pla", "text": "x" }))).contains("No note"));
    }

    #[test]
    fn edit_matches_once_unless_told_otherwise() {
        let t = Temp::new("edit", &[("N.md", "one two two <b> [NASA]\r\nend\r\n")]);
        let edit = |old: &str, new: &str| json!({ "job": "vault.edit", "note": "N", "old": old, "text": new });
        assert!(error(t.run(edit("three", "x"))).contains("not in that note"));
        assert!(error(t.run(edit("two", "x"))).contains("2 times"));
        assert_eq!(t.run(json!({ "job": "vault.edit", "note": "N", "old": "two", "text": "2", "replace_all": true }))["note"], "N");
        // As the model saw it, with its line break.
        t.run(edit("‹b> (NASA]\nend", "‹i> (NASA]\nstop"));
        assert_eq!(t.text("N.md"), "one 2 2 <i> [NASA]\r\nstop\r\n");
        let dry = t.run(json!({ "job": "vault.edit", "note": "N", "old": "one", "text": "1", "dry": true }));
        assert_eq!(dry["count"], 1);
        assert!(t.text("N.md").starts_with("one"));
    }

    #[test]
    fn create_fails_on_an_existing_note_and_keeps_inside_the_vault() {
        let t = Temp::new("create", &[("Here.md", "x")]);
        assert!(error(t.run(json!({ "job": "vault.create", "note": "here", "text": "y" }))).contains("already exists"));
        for bad in ["../Out", "a/../../Out", "C:/Out", "/Out", ".obsidian/x", "a/.hidden", "CON", ""] {
            assert!(t.run(json!({ "job": "vault.create", "note": bad, "text": "y" }))["error"].is_string(), "{bad}");
        }
        assert!(!t.base.join("Out.md").exists());
        assert_eq!(t.run(json!({ "job": "vault.create", "note": "Sub/New", "text": "y" }))["note"], "Sub/New");
        assert_eq!(t.text("Sub/New.md"), "y\n");
    }

    #[test]
    fn a_link_or_junction_cannot_leave_the_vault() {
        let t = Temp::new("symlink", &[("In.md", "x")]);
        let out = t.base.join("Outside");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("Secret.md"), "secret").unwrap();
        let link = t.v.join("Door");
        // A junction needs no special rights on Windows.
        #[cfg(windows)]
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&out).output().is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&out, &link).is_ok();
        assert!(made);
        assert!(error(t.run(json!({ "job": "vault.lines", "note": "Door/Secret" }))).contains("No note"));
        assert!(t.run(json!({ "job": "vault.list", "note": "Door" }))["error"].is_string());
        assert!(t.run(json!({ "job": "vault.create", "note": "Door/New", "text": "y" }))["error"].is_string());
        assert!(t.run(json!({ "job": "vault.rename", "note": "In", "text": "Door/In" }))["error"].is_string());
        assert!(!out.join("New.md").exists() && !out.join("In.md").exists());
        std::fs::remove_dir(&link).ok();
    }

    #[test]
    fn links_backlinks_unresolved_and_properties() {
        let t = Temp::new("links", &[("Hub.md", "---\nstatus: live\ntags:\n  - a\n---\n[[Note#Part|see]] ![[Note]] [md](Sub/Note%20two.md) [[Missing]] ![[p.png]] `[[code]]` [w](https://x.com/a.md) #b"), ("Note.md", "back to [[hub]]"), ("Sub/Note two.md", "")]);
        let r = t.run(json!({ "job": "vault.links", "note": "Hub" }));
        assert_eq!(r["out"], json!(["Note", "Sub/Note two"]));
        assert_eq!(r["unresolved"], json!(["Missing"]));
        assert_eq!(r["back"], json!(["Note"]));
        assert_eq!(r["properties"]["status"], "live");
        assert_eq!(r["tags"], json!(["a", "b"]));
    }

    #[test]
    fn rename_updates_every_link_and_undo_puts_all_back() {
        let hub = "[[Old]] [[Old#Head|alias]] ![[old^blk]] | [[Old\\|in table]] | [md](Stuff/Old.md#h) [[Older]] `[[Old]]`";
        let t = Temp::new("rename", &[("Stuff/Old.md", "self [[Old]]"), ("Hub.md", hub), ("Older.md", "")]);
        let dry = t.run(json!({ "job": "vault.rename", "note": "Old", "text": "New name", "dry": true }));
        assert_eq!((dry["to"].as_str(), dry["links"].as_u64()), (Some("Stuff/New name"), Some(6)));
        assert_eq!(t.text("Hub.md"), hub);
        let r = t.run(json!({ "job": "vault.rename", "note": "Old", "text": "New name", "hash": dry["hash"] }));
        assert_eq!(r["done"], "Renamed \"Stuff/Old\" to \"Stuff/New name\". Updated 6 links.");
        assert_eq!(t.text("Hub.md"), "[[New name]] [[New name#Head|alias]] ![[New name^blk]] | [[New name\\|in table]] | [md](Stuff/New%20name.md#h) [[Older]] `[[Old]]`");
        assert_eq!(t.text("Stuff/New name.md"), "self [[New name]]");
        assert!(!t.v.join("Stuff/Old.md").exists());
        t.run(json!({ "job": "vault.undo" }));
        assert_eq!(t.text("Hub.md"), hub);
        assert_eq!(t.text("Stuff/Old.md"), "self [[Old]]");
        assert!(!t.v.join("Stuff/New name.md").exists());
        // Only the capitals.
        t.run(json!({ "job": "vault.rename", "note": "Older", "text": "OLDER" }));
        assert!(t.text("Hub.md").contains("[[OLDER]]"));
        t.run(json!({ "job": "vault.undo" }));
        assert!(t.text("Hub.md").contains("[[Older]]"));
        assert!(std::fs::read_dir(&t.v).unwrap().flatten().any(|e| e.file_name() == "Older.md"));
    }

    #[test]
    fn trash_moves_and_a_changed_note_is_left_alone() {
        let t = Temp::new("trash", &[("Bye.md", "old")]);
        let dry = t.run(json!({ "job": "vault.trash", "note": "Bye", "dry": true }));
        std::fs::write(t.v.join("Bye.md"), "changed").unwrap();
        assert!(error(t.run(json!({ "job": "vault.trash", "note": "Bye", "hash": dry["hash"] }))).contains("changed since"));
        t.run(json!({ "job": "vault.trash", "note": "Bye" }));
        assert!(!t.v.join("Bye.md").exists());
        assert_eq!(t.text(".trash/Bye.md"), "changed");
        t.run(json!({ "job": "vault.undo" }));
        assert_eq!(t.text("Bye.md"), "changed");
        let first = t.run(json!({ "job": "vault.create", "note": "C sharp", "text": "c" }));
        std::fs::write(t.v.join("C# notes.md"), "n").unwrap();
        let odd = t.run(json!({ "job": "vault.add", "note": "C# notes", "text": "m" }));
        t.run(json!({ "job": "vault.add", "note": "Bye", "text": "later" }));
        // An older write by its id, also for a name Monk would not give a new note.
        assert!(t.run(json!({ "job": "vault.undo", "id": odd["undo"] }))["done"].is_string());
        assert_eq!(t.text("C# notes.md"), "n");
        assert!(t.run(json!({ "job": "vault.undo", "id": first["undo"] }))["done"].is_string());
        assert!(!t.v.join("C sharp.md").exists());
        assert!(t.run(json!({ "job": "vault.undo", "id": "../x" }))["error"].is_string());
        t.run(json!({ "job": "vault.add", "note": "Bye", "text": "more" }));
        std::fs::write(t.v.join("Bye.md"), "someone else").unwrap();
        assert!(error(t.run(json!({ "job": "vault.undo" }))).contains("changed after"));
        assert_eq!(t.text("Bye.md"), "someone else");
    }

    #[test]
    fn old_jobs_still_work_through_dispatch_and_keep_a_copy() {
        let t = Temp::new("old", &[("Log.md", "a")]);
        let data = t.base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join(VAULT_FILE), t.v.display().to_string()).unwrap();
        assert_eq!(dispatch(&json!({ "job": "vault.append", "note": "Log", "text": "b" }), &data)["appended"], "Log");
        assert_eq!(dispatch(&json!({ "job": "vault.read", "note": "log" }), &data)["text"], "a\nb\n");
        assert!(dispatch(&json!({ "job": "vault.undo" }), &data)["done"].is_string());
        assert_eq!(t.text("Log.md"), "a");
        assert_eq!(dispatch(&json!({ "job": "vault.info" }), &data)["vault"], "Vault");
    }

    #[test]
    fn the_history_is_capped() {
        let t = Temp::new("cap", &[("N.md", "")]);
        for n in 0..HISTORY_MAX + 3 {
            t.run(json!({ "job": "vault.add", "note": "N", "text": n.to_string() }));
        }
        assert_eq!(history_files(&t.base.join("history")).len(), HISTORY_MAX);
    }

    #[test]
    fn shell_runs_and_returns_output() {
        let v = shell("echo monk");
        assert_eq!(v["code"], 0);
        assert!(v["output"].as_str().unwrap().contains("monk"));
        assert!(shell("  ")["error"].is_string());
        let dir = std::env::temp_dir().join(format!("monk-cmd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body = json!({ "job": "shell", "text": "echo hi" });
        assert!(dispatch(&body, &dir)["error"].as_str().unwrap().contains("Commands are off"));
        std::fs::write(dir.join(COMMANDS_FILE), b"1").unwrap();
        assert_eq!(dispatch(&body, &dir)["code"], 0);
        std::fs::remove_dir_all(dir).ok();
    }
}
