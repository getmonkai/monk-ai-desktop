// What the paired phone last said about itself: usage, network calls, a few settings and its web search keys.
// It comes with sync.pull ({ after, phone }) and replaces what came before, so nothing is counted twice.
// The keys go into this app's own sealed secrets; the box keeps only their hashes, to know which came from the phone.
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{crypto, phone::Phone};

const BOX: &str = "phone.box";
// Its time says when the phone was last here. It exists only while a phone is paired.
const SEEN: &str = "phone.seen";
// The services in the app's src/web/providers.ts.
const KEY_IDS: [&str; 6] = ["parallel", "firecrawl", "brave", "tavily", "exa", "you"];

fn gone(dir: &Path, name: &str) -> std::io::Result<()> {
    std::fs::remove_file(dir.join(name)).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
}

pub fn seen_at(dir: &Path) -> Option<i64> {
    let t = std::fs::metadata(dir.join(SEEN)).ok()?.modified().ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
}

// Called for every request the phone sends, so it writes at most twice a minute.
pub fn saw(dir: &Path, now: i64) {
    if seen_at(dir).is_none_or(|t| (now - t).abs() > Duration::from_secs(30).as_millis() as i64) {
        let _ = std::fs::write(dir.join(SEEN), b"");
    }
}

fn read(dir: &Path, key: &crypto::Key) -> Value {
    std::fs::read_to_string(dir.join(BOX)).ok().and_then(|t| crypto::open(key, &t)).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

fn hash(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

// The version the phone sent last, or "" when there is none: the phone sends again when it differs.
pub fn version(p: &Phone) -> String {
    read(p.dir(), p.key())["v"].as_str().unwrap_or("").into()
}

// For the window. No keys and no hashes.
pub fn shown(p: &Phone) -> Value {
    let mut b = read(p.dir(), p.key());
    b.as_object_mut().map(|o| o.remove("from"));
    b
}

pub fn take(p: &Phone, sent: &Value) -> Result<(), String> {
    let Some(v) = sent["v"].as_str() else { return Err("Bad phone data.".into()) };
    let had = read(p.dir(), p.key())["from"].clone();
    let mut from = json!({});
    p.secrets(true, |s| {
        for id in KEY_IDS {
            let name = format!("monk.web.key.{id}");
            let before = had[id].as_str();
            match sent["keys"][id].as_str().filter(|k| !k.is_empty() && k.len() < 1000) {
                Some(k) => {
                    let h = hash(k);
                    // Only a key that is new on the phone: one changed or removed here stays as it is here.
                    if before != Some(h.as_str()) {
                        s.insert(name, k.into());
                    }
                    from[id] = json!(h);
                }
                None if before.is_some() && s.get(&name).map(|k| hash(k)).as_deref() == before => drop(s.remove(&name)),
                None => {}
            }
        }
    })?;
    write(p, &json!({ "v": v, "name": sent["name"], "usage": sent["usage"], "net": sent["net"], "logos": sent["logos"], "settings": sent["settings"], "from": from }))
}

fn write(p: &Phone, b: &Value) -> Result<(), String> {
    let part = p.dir().join("phone.part");
    std::fs::write(&part, crypto::seal(p.key(), b.to_string().as_bytes())).map_err(|e| e.to_string())?;
    std::fs::rename(&part, p.dir().join(BOX)).map_err(|e| e.to_string())
}

// "Delete everything" on the phone: what it sent goes, and so do its keys where they are still the phone's.
pub fn forget(p: &Phone) -> Result<(), String> {
    if p.dir().join(BOX).exists() {
        take(p, &json!({ "v": "", "keys": {} }))?;
    }
    gone(p.dir(), BOX).map_err(|e| e.to_string())
}

// A new pairing code: no phone is paired until one scans it.
pub fn unpaired(dir: &Path) -> std::io::Result<()> {
    gone(dir, SEEN)
}

// Then its usage and calls go too. The search keys stay in use here, and are still known as the phone's.
pub fn clear(p: &Phone) -> Result<(), String> {
    let b = read(p.dir(), p.key());
    if b.is_null() { Ok(()) } else { write(p, &json!({ "v": "", "from": b["from"] })) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone() -> Phone {
        let d = std::env::temp_dir().join(format!("monk-mirror-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&d).unwrap();
        Phone::new(&d, [3u8; 32])
    }
    fn key(p: &Phone, id: &str) -> Option<String> {
        p.secrets(false, |s| s.get(&format!("monk.web.key.{id}")).cloned()).unwrap()
    }
    fn set(p: &Phone, id: &str, v: Option<&str>) {
        p.secrets(true, |s| match v {
            Some(v) => drop(s.insert(format!("monk.web.key.{id}"), v.into())),
            None => drop(s.remove(&format!("monk.web.key.{id}"))),
        })
        .unwrap();
    }

    #[test]
    fn the_same_data_twice_is_kept_once_and_never_shows_a_key() {
        let p = phone();
        let s = json!({ "v": "a", "name": "iPhone", "usage": [["2026-12-01", "m", 5, 6, 1]], "keys": { "exa": "test-key-1", "nope": "x" } });
        take(&p, &s).unwrap();
        take(&p, &s).unwrap();
        assert_eq!(version(&p), "a");
        let w = shown(&p);
        assert_eq!(w["usage"].as_array().unwrap().len(), 1);
        assert!(!w.to_string().contains("test-key-1") && w["from"].is_null() && w["keys"].is_null());
        let raw = std::fs::read_to_string(p.dir().join(BOX)).unwrap();
        assert!(!raw.contains("iPhone") && !raw.contains("test-key-1"));
        assert_eq!(key(&p, "exa").as_deref(), Some("test-key-1"));
        assert_eq!(key(&p, "nope"), None);
    }

    #[test]
    fn a_choice_made_here_is_not_undone_by_the_same_phone_key() {
        let p = phone();
        let s = json!({ "v": "a", "keys": { "exa": "one" } });
        take(&p, &s).unwrap();
        set(&p, "exa", None);
        take(&p, &s).unwrap();
        assert_eq!(key(&p, "exa"), None);
        take(&p, &json!({ "v": "b", "keys": { "exa": "two" } })).unwrap();
        assert_eq!(key(&p, "exa").as_deref(), Some("two"));
        // Unpaired: what it sent is gone, its key still works here.
        clear(&p).unwrap();
        assert_eq!((version(&p).as_str(), key(&p, "exa").as_deref()), ("", Some("two")));
        // Removed on the phone: the phone's own key goes here too, a key typed here stays.
        take(&p, &json!({ "v": "c", "keys": {} })).unwrap();
        assert_eq!(key(&p, "exa"), None);
        take(&p, &json!({ "v": "d", "keys": { "exa": "one" } })).unwrap();
        set(&p, "exa", Some("mine"));
        forget(&p).unwrap();
        assert_eq!(key(&p, "exa").as_deref(), Some("mine"));
        assert_eq!(version(&p), "");
    }
}
