// The phone's way in: one HTTP endpoint on the local network. Requests and every streamed line are
// secretboxes under the paired key; anything else gets 401. Old or replayed requests are refused.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{Router, body::Body, extract::{DefaultBodyLimit, State}, http::StatusCode, response::Response, routing::post};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use tauri::{Emitter, Manager};

use crate::{Shared, crypto};

pub const DEFAULT_PORT: u16 = 47100;

// MONK_PORT (with MONK_DATA_DIR) runs a second copy for testing next to the installed app.
pub fn port() -> u16 {
    std::env::var("MONK_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT)
}
const MAX_AGE_MS: i64 = 120_000;

// What the owner calls this computer, shown on the phone's Monk+ page. Windows sets COMPUTERNAME; a Mac has `hostname`.
pub fn computer_name() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        std::env::var("COMPUTERNAME")
            .ok()
            .or_else(|| {
                let out = std::process::Command::new("hostname").output().ok()?;
                Some(String::from_utf8_lossy(&out.stdout).trim().trim_end_matches(".local").to_string())
            })
            .unwrap_or_default()
    })
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[derive(Default)]
pub struct Replay(HashMap<String, i64>);

impl Replay {
    // True the first time an id is seen inside the time window.
    pub fn fresh(&mut self, id: &str, t: i64, now: i64) -> bool {
        if (now - t).abs() > MAX_AGE_MS || id.is_empty() || id.len() > 64 {
            return false;
        }
        self.0.retain(|_, seen| now - *seen <= 2 * MAX_AGE_MS);
        self.0.insert(id.to_string(), now).is_none()
    }
}

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/monk/v1", post(handle))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(shared)
}

fn deny() -> Response {
    Response::builder().status(StatusCode::UNAUTHORIZED).body(Body::empty()).unwrap()
}

// Every line carries the request id (rid), so the phone can refuse replies replayed from another request.
pub(crate) fn seal_line(key: &crypto::Key, rid: &str, mut v: Value) -> String {
    v["rid"] = json!(rid);
    crypto::seal(key, v.to_string().as_bytes())
}

fn lines(key: crypto::Key, rid: String, rx: tokio::sync::mpsc::Receiver<Value>) -> Response {
    let stream = tokio_stream_from(rx).map(move |v| Ok::<_, std::convert::Infallible>(format!("{}\n", seal_line(&key, &rid, v))));
    Response::builder().header("content-type", "text/plain").header("cache-control", "no-store").body(Body::from_stream(stream)).unwrap()
}

fn tokio_stream_from(mut rx: tokio::sync::mpsc::Receiver<Value>) -> impl futures_util::Stream<Item = Value> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

async fn handle(State(shared): State<Arc<Shared>>, body: String) -> Response {
    match answer(&shared, &body).await {
        Some((key, rid, rx)) => lines(key, rid, rx),
        None => deny(),
    }
}

// One sealed request, from the home network or the relay (relay.rs): the key, the request id and the reply lines,
// or None when it does not open under the key, is old or replayed, or names no known op.
pub(crate) async fn answer(shared: &Arc<Shared>, body: &str) -> Option<(crypto::Key, String, tokio::sync::mpsc::Receiver<Value>)> {
    let key = *shared.key.lock().await;
    let plain = crypto::open(&key, body)?;
    let req = serde_json::from_slice::<Value>(&plain).ok()?;
    let (id, t) = (req["id"].as_str().unwrap_or(""), req["t"].as_i64().unwrap_or(0));
    if !shared.replay.lock().await.fresh(id, t, now_ms()) {
        return None;
    }
    {
        // Not for a phone that was unpaired while its request was on the way.
        let now_key = shared.key.lock().await;
        if *now_key == key {
            crate::mirror::saw(&shared.data_dir, now_ms());
        }
    }
    let work = crate::updates::work();
    let (tx, rx) = tokio::sync::mpsc::channel::<Value>(64);
    match req["op"].as_str() {
        Some("info") => {
            // Missing (older phones) or not a boolean: leave it as it is. The key check skips a phone unpaired meanwhile.
            if let Some(on) = req["body"]["plus"].as_bool() {
                let now_key = shared.key.lock().await;
                if *now_key == key {
                    let _ = crate::flag(shared.data_dir.join(crate::PLUS_FILE), on);
                }
            }
            let st = shared.state.lock().await;
            let _ = tx.try_send(json!({ "model": st.model_name, "contextTokens": st.server.as_ref().map_or(crate::llama::CONTEXT_TOKENS, |s| s.context), "ready": st.server.is_some(), "name": computer_name(), "commands": crate::tasks::commands_allowed(&shared.data_dir), "away": crate::relay::away_on(&shared.data_dir) }));
        }
        // The reply the phone is writing, for this computer's window (src/computer/live.ts). Shown, never saved.
        Some("live.push") => {
            let l = &req["body"];
            if let (Some(app), Some(chat)) = (shared.app.get(), l["chat"].as_str()) {
                let _ = app.emit("live", json!({ "chat": chat, "text": l["text"].as_str() }));
            }
            let _ = tx.try_send(json!({ "done": true }));
        }
        // The other way: what is written here, until the phone hangs up or is unpaired.
        Some("live.watch") => {
            use tokio::time::{Duration, Instant};
            let (mut news, shared) = (shared.live.subscribe(), shared.clone());
            // Away from home the phone asks for the newest text this often at most, to spare its mobile data.
            let gap = Duration::from_millis(req["body"]["gap"].as_u64().unwrap_or(0).min(2_000));
            tokio::spawn(async move {
                // iOS holds back the first half kilobyte of an answer, and a single "news" line with it.
                let mut line = json!({ "beat": true, "pad": " ".repeat(600) });
                let (mut held, mut next): (Option<Value>, Instant) = (None, Instant::now());
                loop {
                    if *shared.key.lock().await != key || tx.send(line).await.is_err() {
                        break;
                    }
                    line = loop {
                        let wait = if held.is_some() { next } else { Instant::now() + Duration::from_secs(20) };
                        match tokio::time::timeout_at(wait, news.recv()).await {
                            Ok(Ok(v)) if v["text"].is_string() && Instant::now() < next => held = Some(v),
                            Ok(Ok(v)) => {
                                // The end of a reply, or a newer text, makes the held one old.
                                if v["chat"].is_string() {
                                    held = None;
                                }
                                break v;
                            }
                            // It fell behind and may have missed news; the next text is whole again.
                            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => break json!({ "news": true }),
                            Ok(Err(_)) => return,
                            Err(_) => break held.take().unwrap_or_else(|| json!({ "beat": true })),
                        }
                    };
                    if line["text"].is_string() {
                        next = Instant::now() + gap;
                    }
                }
            });
        }
        Some("chat") => {
            let target = shared.state.lock().await.server.as_ref().map(|s| (s.port, s.api_key.clone()));
            let Some((port, api_key)) = target else {
                let _ = tx.try_send(json!({ "error": "No model is running on the computer." }));
                return Some((key, id.to_string(), rx));
            };
            let body = req["body"].clone();
            tokio::spawn(chat(port, api_key, body, tx));
        }
        Some(op @ ("sync.push" | "sync.pull" | "sync.wipe")) => {
            let (op, body, shared) = (op.to_string(), req["body"].clone(), shared.clone());
            tokio::spawn(async move {
                let _work = work;
                let out = tokio::task::spawn_blocking(move || {
                    // The phone's "Delete everything" takes the files of those chats too, never this computer's own keys.
                    let files = if op == "sync.wipe" {
                        let jobs = shared.app.get().map_or(Ok(()), |a| crate::phone::forget_jobs(a, &shared.data_dir, false));
                        crate::phone::forget_chat_files(&shared.data_dir).and(jobs)
                    } else {
                        Ok(())
                    };
                    let mut lines = sync_lines(&shared.store, &op, &body);
                    let mirrored = shared.app.get().map(|a| a.state::<crate::phone::Phone>()).map_or(Ok(()), |p| match op.as_str() {
                        "sync.wipe" => crate::mirror::forget(&p),
                        "sync.pull" => {
                            // Under the key lock, like Monk+: a phone unpaired meanwhile leaves nothing behind.
                            let now_key = shared.key.blocking_lock();
                            let took = if body["phone"].is_object() && *now_key == key { crate::mirror::take(&p, &body["phone"]) } else { Ok(()) };
                            // The phone sends itself only to a computer that says this, and only when it has something newer.
                            if let Some(end) = lines.last_mut().filter(|l| l["done"] == true) {
                                end["phoneHas"] = json!(crate::mirror::version(&p));
                                end["live"] = json!(true);
                                // Where it is now: a laptop gets another address on another network.
                                if let Ok(ip) = local_ip_address::local_ip() {
                                    end["host"] = json!(ip.to_string());
                                }
                                end["usage"] = crate::phone::own_usage(&p);
                            }
                            took
                        }
                        _ => Ok(()),
                    });
                    if op == "sync.push" && body["records"].as_array().is_some_and(|r| !r.is_empty()) {
                        let _ = shared.app.get().map(|a| a.emit("news", ()));
                    }
                    match files.and(mirrored) {
                        Ok(()) => lines,
                        Err(e) => vec![json!({ "error": e })],
                    }
                })
                .await
                .unwrap_or_default();
                for l in out {
                    if tx.send(l).await.is_err() {
                        break;
                    }
                }
            });
        }
        Some("task") => {
            let (body, data_dir) = (req["body"].clone(), shared.data_dir.clone());
            tokio::spawn(async move {
                let _work = work;
                let out = tokio::task::spawn_blocking(move || crate::tasks::dispatch(&body, &data_dir)).await.unwrap_or_default();
                let _ = tx.send(out).await;
            });
        }
        // Jobs of the agent: seen, added, answered and stopped from the phone (agent/ops.rs says what it may do).
        Some("agent") => {
            let (body, shared) = (req["body"].clone(), shared.clone());
            tokio::spawn(async move {
                let _work = work;
                let out = tokio::task::spawn_blocking(move || {
                    let agent = shared.app.get().and_then(|a| a.try_state::<Arc<crate::agent::Agent>>().map(|s| s.inner().clone())).ok_or("Jobs are not available on this computer.")?;
                    agent.ask(body["do"].as_str().unwrap_or(""), &body["args"], true)
                })
                .await
                .unwrap_or_else(|_| Err("That did not work.".into()));
                let _ = tx.send(out.map_or_else(|e| json!({ "error": e }), |v| json!({ "got": v }))).await;
            });
        }
        _ => return None,
    }
    Some((key, id.to_string(), rx))
}

// Plan 7b sync ops; the phone's src/sync/sync.ts speaks the same format. Every answer names the store id.
pub fn sync_lines(store: &std::sync::Mutex<crate::store::Store>, op: &str, body: &Value) -> Vec<Value> {
    const BATCH: usize = 500;
    let Ok(mut s) = store.lock() else { return vec![json!({ "error": "The synced data is not available." })] };
    let fail = |e: rusqlite::Error| vec![json!({ "error": format!("Sync failed on the computer: {e}") })];
    match op {
        "sync.push" => {
            let Ok(recs) = serde_json::from_value::<Vec<crate::store::Record>>(body["records"].clone()) else {
                return vec![json!({ "error": "Bad sync records." })];
            };
            if recs.iter().any(|r| !crate::store::TABLES.contains(&r.table.as_str())) {
                return vec![json!({ "error": "Unknown sync table." })];
            }
            match s.push(&recs) {
                Ok(last) => vec![json!({ "storeId": s.store_id(), "last": last })],
                Err(e) => fail(e),
            }
        }
        "sync.pull" => {
            let mut after = body["after"].as_i64().unwrap_or(0);
            let mut out = vec![];
            loop {
                let recs = match s.pull(after, BATCH) {
                    Ok(r) => r,
                    Err(e) => return fail(e),
                };
                let n = recs.len();
                if n == 0 {
                    break;
                }
                after = s.change_no_of(&recs[n - 1]).unwrap_or(after);
                out.push(json!({ "records": recs }));
                if n < BATCH {
                    break;
                }
            }
            out.push(json!({ "storeId": s.store_id(), "done": true, "last": s.last() }));
            out
        }
        _ => match s.wipe() {
            Ok(()) => vec![json!({ "storeId": s.store_id() })],
            Err(e) => fail(e),
        },
    }
}

// Only these fields are passed to llama-server; the phone cannot set anything else (paths, slots, grammar files).
fn to_openai(b: &Value) -> Value {
    let mut out = json!({ "stream": true, "stream_options": { "include_usage": true } });
    for k in ["messages", "tools", "tool_choice", "temperature", "response_format"] {
        if !b[k].is_null() {
            out[k] = b[k].clone();
        }
    }
    // The phone's repeat guard (DRY). llama-server refuses -1 ("whole context") and reads 0 as off, so -1 becomes a
    // window longer than any context (audit 2026-12-17: computer replies had no repeat guard).
    for k in ["dry_multiplier", "dry_base"] {
        if let Some(v) = b[k].as_f64() {
            out[k] = json!(v.clamp(0.0, 10.0));
        }
    }
    if let Some(v) = b["dry_allowed_length"].as_i64() {
        out["dry_allowed_length"] = json!(v.clamp(0, 64));
    }
    if let Some(v) = b["dry_penalty_last_n"].as_i64() {
        out["dry_penalty_last_n"] = json!(if v < 0 { 131_072 } else { v });
    }
    // Model settings, the phone's and this computer's.
    for (k, to, low, high) in [("top_p", "top_p", 0.0, 1.0), ("min_p", "min_p", 0.0, 1.0), ("penalty_repeat", "repeat_penalty", 1.0, 2.0)] {
        if let Some(v) = b[k].as_f64() {
            out[to] = json!(v.clamp(low, high));
        }
    }
    if let Some(v) = b["top_k"].as_i64() {
        out["top_k"] = json!(v.clamp(0, 1000));
    }
    // -1 means a new one each time, which is also what leaving it out does.
    if let Some(v) = b["seed"].as_u64() {
        out["seed"] = json!(v.min(u32::MAX as u64 - 1));
    }
    // Small numbers are the phone's short passes (titles, cards). Anything else is a reply, which has no limit: it ends
    // when the model is done or the context is full.
    // The most a thought may take, so a small model that goes round in circles still answers.
    if let Some(v) = b["thinking_budget_tokens"].as_u64() {
        out["thinking_budget_tokens"] = json!(v);
        out["reasoning_budget_message"] = b["thinking_budget_message"].clone();
    }
    out["max_tokens"] = json!(b["n_predict"].as_u64().filter(|n| *n <= 4096).map_or(-1, |n| n as i64));
    out["chat_template_kwargs"] = json!({ "enable_thinking": b["enable_thinking"].as_bool().unwrap_or(false) });
    // JSON output: a thinking model's <think> breaks the grammar, so have llama-server take the thought out first.
    if !b["response_format"].is_null() {
        out["reasoning_format"] = json!("deepseek");
    }
    out
}

// Whether the context was full, and the error to show when it was something else.
fn how_it_ended(finish: &str, failed: Option<String>, no_limit: bool) -> (bool, Option<String>) {
    match failed {
        Some(e) if e.to_lowercase().contains("context") => (true, None),
        Some(e) => (false, Some(e)),
        None => (finish == "length" && no_limit, None),
    }
}

// The new text of one piece of a stream.
fn tagged(delta: &Value, thinking: &mut bool) -> Option<String> {
    let part = |k: &str| delta[k].as_str().filter(|t| !t.is_empty());
    let mut out = String::new();
    if let Some(t) = part("reasoning_content") {
        if !std::mem::replace(thinking, true) {
            out.push_str("<think>");
        }
        out.push_str(t);
    }
    if let Some(t) = part("content") {
        if std::mem::replace(thinking, false) {
            out.push_str("</think>");
        }
        out.push_str(t);
    }
    (!out.is_empty()).then_some(out)
}

pub(crate) async fn chat(port: u16, api_key: String, body: Value, tx: tokio::sync::mpsc::Sender<Value>) {
    let _work = crate::updates::work();
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    let body = to_openai(&body);
    let res = match reqwest::Client::new().post(url).bearer_auth(api_key).json(&body).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let _ = tx.send(json!({ "error": format!("The computer's model refused the request ({}).", r.status().as_u16()) })).await;
            return;
        }
        Err(_) => {
            let _ = tx.send(json!({ "error": "The computer's model is not answering." })).await;
            return;
        }
    };
    let mut content = String::new();
    let mut calls: Vec<Value> = Vec::new();
    let mut usage = json!({});
    let mut finish = String::new();
    let (mut tps, mut read_tps) = (json!(null), json!(null));
    // A stream that broke, or said "error" half way, used to look like a finished reply, so it stopped with no reason.
    let mut failed: Option<String> = None;
    // A thought the engine took out of the text (gpt-oss) gets its tags back, so both apps split it as usual.
    let mut thinking = false;
    let mut buf = String::new();
    let mut stream = res.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            failed = Some("The model stopped in the middle of the answer.".into());
            break;
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(i) = buf.find('\n') {
            let line = buf[..i].trim().to_string();
            buf.drain(..=i);
            let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
            if data == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
            if v["error"].is_object() {
                let why = v["error"]["message"].as_str().unwrap_or("The model stopped in the middle of the answer.");
                failed = Some(why.to_string());
            }
            if v["timings"]["predicted_per_second"].is_number() {
                tps = v["timings"]["predicted_per_second"].clone();
                read_tps = v["timings"]["prompt_per_second"].clone();
            }
            if v["usage"].is_object() {
                usage = v["usage"].clone();
            }
            if let Some(f) = v["choices"][0]["finish_reason"].as_str() {
                finish = f.to_string();
            }
            let delta = &v["choices"][0]["delta"];
            if let Some(t) = tagged(delta, &mut thinking) {
                content.push_str(&t);
                // The phone stopped listening (Stop or gone): dropping the stream stops llama-server.
                if tx.send(json!({ "token": t })).await.is_err() {
                    return;
                }
            }
            // Tool calls arrive in pieces by index; join name and argument pieces.
            for d in delta["tool_calls"].as_array().into_iter().flatten() {
                let idx = d["index"].as_u64().unwrap_or(0) as usize;
                while calls.len() <= idx {
                    calls.push(json!({ "type": "function", "function": { "name": "", "arguments": "" } }));
                }
                let c = &mut calls[idx];
                if let Some(id) = d["id"].as_str() {
                    c["id"] = json!(id);
                }
                for f in ["name", "arguments"] {
                    if let Some(p) = d["function"][f].as_str() {
                        let joined = format!("{}{}", c["function"][f].as_str().unwrap_or(""), p);
                        c["function"][f] = json!(joined);
                    }
                }
            }
        }
    }
    let (out_of_room, error) = how_it_ended(&finish, failed, body["max_tokens"] == -1);
    // What was written is kept, with the reason beside it. With nothing written the error stands alone.
    if let Some(e) = error.clone().filter(|_| content.is_empty()) {
        let _ = tx.send(json!({ "error": e })).await;
        return;
    }
    let _ = tx
        .send(json!({
            "done": true,
            "content": content,
            "tool_calls": calls,
            "tokens_evaluated": usage["prompt_tokens"].as_u64().unwrap_or(0),
            "tokens_predicted": usage["completion_tokens"].as_u64().unwrap_or(0),
            "tps": tps,
            "read_tps": read_tps,
            "broke": error.is_some(),
            // Without a token limit, "length" means the context is full.
            "context_full": out_of_room,
        }))
        .await;
}

pub async fn serve(shared: Arc<Shared>) {
    let port = port();
    let Ok(listener) = tokio::net::TcpListener::bind(("0.0.0.0", port)).await else {
        *shared.link_error.lock().await = Some(format!("Port {port} is in use. Close the other Monk AI window."));
        return;
    };
    let _ = axum::serve(listener, router(shared)).await;
}

pub type ReplayLock = Mutex<Replay>;

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> std::sync::Mutex<crate::store::Store> {
        std::sync::Mutex::new(crate::store::Store::open(std::path::Path::new(":memory:"), [5u8; 32]).unwrap())
    }
    #[test]
    fn a_thought_taken_out_by_the_engine_gets_its_tags_back() {
        let mut on = false;
        let all: String = [json!({ "reasoning_content": "Hm" }), json!({ "reasoning_content": "m." }), json!({ "content": "Hi" }), json!({ "content": "!" }), json!({ "role": "assistant" })]
            .iter()
            .filter_map(|d| tagged(d, &mut on))
            .collect();
        assert_eq!(all, "<think>Hmm.</think>Hi!");
    }
    #[tokio::test]
    async fn a_phone_that_listens_gets_what_is_written_here_until_it_is_unpaired() {
        let key = [7u8; 32];
        let shared = crate::tests::shared(key);
        let ask = |id: &str| crypto::seal(&key, json!({ "id": id, "t": now_ms(), "op": "live.watch", "body": {} }).to_string().as_bytes());
        let (_, _, mut rx) = answer(&shared, &ask("a")).await.unwrap();
        assert_eq!(rx.recv().await.unwrap()["beat"], true);
        shared.live.send(json!({ "chat": "c1", "text": "Hel" })).unwrap();
        assert_eq!(rx.recv().await.unwrap(), json!({ "chat": "c1", "text": "Hel" }));
        *shared.key.lock().await = [8u8; 32];
        shared.live.send(json!({ "chat": "c1", "text": "Hello" })).unwrap();
        assert!(rx.recv().await.is_none());
        assert!(answer(&shared, &ask("b")).await.is_none());
    }
    #[tokio::test]
    async fn a_phone_away_from_home_gets_the_newest_text_now_and_then_and_never_misses_the_end() {
        let key = [7u8; 32];
        let shared = crate::tests::shared(key);
        let ask = crypto::seal(&key, json!({ "id": "a", "t": now_ms(), "op": "live.watch", "body": { "gap": 100 } }).to_string().as_bytes());
        let (_, _, mut rx) = answer(&shared, &ask).await.unwrap();
        rx.recv().await.unwrap();
        for n in 1..=5 {
            shared.live.send(json!({ "chat": "c1", "text": "x".repeat(n) })).unwrap();
        }
        assert_eq!(rx.recv().await.unwrap()["text"], "x");
        assert_eq!(rx.recv().await.unwrap()["text"], "xxxxx");
        shared.live.send(json!({ "chat": "c1", "text": "xxxxxx" })).unwrap();
        shared.live.send(json!({ "news": true })).unwrap();
        shared.live.send(json!({ "chat": "c1", "text": null })).unwrap();
        assert_eq!(rx.recv().await.unwrap()["news"], true);
        assert!(rx.recv().await.unwrap()["text"].is_null());
        assert!(tokio::time::timeout(std::time::Duration::from_millis(150), rx.recv()).await.is_err());
    }

    fn recs(n: usize) -> Value {
        json!({ "records": (0..n).map(|i| json!({ "table": "notes", "id": format!("n{i}"), "updated_at": 1, "deleted": 0, "data": { "title": "t" } })).collect::<Vec<_>>() })
    }

    #[test]
    fn a_reply_that_breaks_off_says_why() {
        assert_eq!(how_it_ended("length", None, true), (true, None));
        assert_eq!(how_it_ended("length", None, false), (false, None));
        assert_eq!(how_it_ended("stop", None, true), (false, None));
        assert_eq!(how_it_ended("", Some("Context size has been exceeded.".into()), true), (true, None));
        assert_eq!(how_it_ended("", Some("boom".into()), true), (false, Some("boom".into())));
    }

    #[test]
    fn a_thought_gets_its_limit_only_when_one_is_set() {
        let on = to_openai(&json!({ "thinking_budget_tokens": 3072, "thinking_budget_message": "Enough." }));
        assert_eq!((&on["thinking_budget_tokens"], &on["reasoning_budget_message"]), (&json!(3072), &json!("Enough.")));
        assert!(to_openai(&json!({ "thinking_budget_tokens": -1 }))["thinking_budget_tokens"].is_null());
    }

    #[test]
    fn push_then_pull_round_trips_records() {
        let s = store();
        let a = sync_lines(&s, "sync.push", &recs(2));
        assert_eq!(a[0]["last"], 2);
        let p = sync_lines(&s, "sync.pull", &json!({ "after": 0 }));
        assert_eq!(p[0]["records"][1]["id"], "n1");
        assert_eq!(p[0]["records"][0]["data"]["title"], "t");
        assert_eq!(p.last().unwrap()["done"], true);
    }

    #[test]
    fn pull_streams_in_batches_of_500_then_done() {
        let s = store();
        sync_lines(&s, "sync.push", &recs(501));
        let p = sync_lines(&s, "sync.pull", &json!({ "after": 0 }));
        assert_eq!(p.len(), 3);
        assert_eq!(p[0]["records"].as_array().unwrap().len(), 500);
        assert_eq!(p[1]["records"].as_array().unwrap().len(), 1);
        assert_eq!(p[2]["last"], 501);
    }

    #[test]
    fn every_sync_reply_names_the_store_id() {
        let s = store();
        let id = sync_lines(&s, "sync.push", &recs(1))[0]["storeId"].clone();
        assert!(id.as_str().is_some_and(|x| !x.is_empty()));
        assert_eq!(sync_lines(&s, "sync.pull", &json!({ "after": 0 })).last().unwrap()["storeId"], id);
        assert_ne!(sync_lines(&s, "sync.wipe", &json!({}))[0]["storeId"], id);
    }

    #[test]
    fn skills_are_kept_and_sent_on() {
        let s = store();
        sync_lines(&s, "sync.push", &json!({ "records": [{ "table": "skills", "id": "k1", "updated_at": 1, "deleted": 0, "data": { "name": "Weekly report", "steps": "[]" } }] }));
        let p = sync_lines(&s, "sync.pull", &json!({ "after": 0 }));
        assert_eq!(p[0]["records"][0]["table"], "skills");
        assert_eq!(p[0]["records"][0]["data"]["name"], "Weekly report");
    }

    #[test]
    fn unknown_table_is_refused() {
        let s = store();
        let r = sync_lines(&s, "sync.push", &json!({ "records": [{ "table": "settings", "id": "x", "updated_at": 1, "deleted": 0, "data": {} }] }));
        assert!(r[0]["error"].is_string());
    }

    #[tokio::test]
    async fn info_sets_monk_plus_and_unpairing_clears_it() {
        let (old, new) = ([7u8; 32], [8u8; 32]);
        let shared = crate::tests::shared(old);
        let dir = shared.data_dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let on = || dir.join(crate::PLUS_FILE).exists();
        let info = |key: crypto::Key, id: &str, body: Value| {
            let shared = shared.clone();
            let sealed = crypto::seal(&key, json!({ "t": now_ms(), "id": id, "op": "info", "body": body }).to_string().as_bytes());
            async move { answer(&shared, &sealed).await.is_some() }
        };
        assert!(info(old, "1", json!({})).await && !on());
        assert!(info(old, "2", json!({ "plus": true })).await && on());
        assert!(info(old, "3", json!({})).await && on());
        assert!(info(old, "4", json!({ "plus": "false" })).await && on());
        assert!(!info(new, "5", json!({ "plus": false })).await && on());
        assert!(info(old, "6", json!({ "plus": false })).await && !on());
        assert!(info(old, "7", json!({})).await && !on());
        assert!(info(old, "8", json!({ "plus": true })).await && on());
        assert!(crate::mirror::seen_at(&dir).is_some());
        crate::swap_key(&shared, new).await.unwrap();
        assert!(!on() && crate::mirror::seen_at(&dir).is_none());
        assert!(!info(old, "9", json!({ "plus": true })).await && !on() && crate::mirror::seen_at(&dir).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replay_refuses_repeats_and_old_requests() {
        let mut r = Replay::default();
        assert!(r.fresh("a", 1_000_000, 1_000_000));
        assert!(!r.fresh("a", 1_000_000, 1_000_500));
        assert!(!r.fresh("b", 1_000_000, 1_000_000 + MAX_AGE_MS + 1));
        assert!(!r.fresh("", 1_000_000, 1_000_000));
    }

    #[test]
    fn only_allowed_fields_reach_llama_server() {
        let b = json!({ "messages": [], "n_predict": 99999, "enable_thinking": true, "slot_id": 3, "model": "/etc/passwd" });
        let o = to_openai(&b);
        assert_eq!(o["max_tokens"], -1);
        assert_eq!(to_openai(&json!({ "messages": [], "n_predict": -1 }))["max_tokens"], -1);
        assert_eq!(to_openai(&json!({ "messages": [], "n_predict": 500 }))["max_tokens"], 500);
        let d = to_openai(&json!({ "messages": [], "dry_multiplier": 0.8, "dry_penalty_last_n": -1 }));
        assert_eq!(d["dry_multiplier"], 0.8);
        assert_eq!(d["dry_penalty_last_n"], 131_072);
        assert_eq!(o["chat_template_kwargs"]["enable_thinking"], true);
        assert!(o["slot_id"].is_null() && o["model"].is_null());
        assert!(o["reasoning_format"].is_null());
        let t = to_openai(&json!({ "messages": [], "top_p": 0.9, "top_k": 20, "min_p": 0.1, "penalty_repeat": 9.0, "seed": 42 }));
        assert_eq!((t["top_p"].as_f64(), t["top_k"].as_i64(), t["min_p"].as_f64(), t["repeat_penalty"].as_f64(), t["seed"].as_u64()), (Some(0.9), Some(20), Some(0.1), Some(2.0), Some(42)));
        assert!(to_openai(&json!({ "messages": [], "seed": -1 }))["seed"].is_null());
        // A form is written in the order of its fields. Sorted by name, a small model could not end a job (2027-01-01): 1 of 12 steps right, not 11.
        let form: Value = serde_json::from_str(r#"{"messages":[],"response_format":{"properties":{"next":1,"answer":2}}}"#).unwrap();
        assert!(to_openai(&form).to_string().contains(r#"{"next":1,"answer":2}"#));
        let j = to_openai(&json!({ "messages": [], "response_format": { "type": "json_schema" } }));
        assert_eq!(j["reasoning_format"], "deepseek");
    }
}

