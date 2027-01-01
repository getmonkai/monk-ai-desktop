// The one door to jobs, for the window (agent_do) and for the paired phone (link.rs, "agent").
use std::path::PathBuf;

use serde_json::{Value, json};
use tauri::State;

use super::{Agent, CHATS, PHONE, PLANS, SCREEN};

const PHONE_MAY: [&str; 8] = ["jobs", "job", "add", "answer", "stop", "undo", "plans", "plan.pick"];
// A long job's steps, without the whole text of every file it read.
const SHOWN: usize = 600;

fn short(mut v: Value) -> Value {
    if let Some(r) = v["result"].as_str().filter(|r| r.chars().count() > SHOWN) {
        v["result"] = json!(format!("{}…", r.chars().take(SHOWN).collect::<String>()));
    }
    v
}

impl Agent {
    pub fn ask(&self, op: &str, a: &Value, phone: bool) -> Result<Value, String> {
        if phone {
            if !self.db().granted(PHONE)? {
                return Err("Turn on Jobs from my phone on the computer first.".into());
            }
            if !PHONE_MAY.contains(&op) {
                return Err("Only the computer can do that.".into());
            }
        }
        let s = |k: &str| a[k].as_str().unwrap_or("");
        let step = || a["step"].as_i64().ok_or("That step does not exist.".to_string());
        let now = (self.now)();
        Ok(match op {
            "jobs" => {
                let db = self.db();
                let mut all = vec![];
                for j in db.jobs()? {
                    let steps = db.steps(&j.id)?;
                    let asks = steps.iter().find(|s| s.state == "waiting").map(|s| short(json!(s)));
                    let last = steps.last().map(|s| s.label.clone());
                    let mut v = json!(j);
                    if phone {
                        v["memo"] = Value::Null;
                    }
                    v["count"] = json!(steps.len());
                    v["asks"] = json!(asks);
                    v["last"] = json!(last);
                    all.push(v);
                }
                json!(all)
            }
            "job" => {
                let j = self.db().job(s("job"))?;
                let steps = self.db().steps(&j.id)?;
                json!({ "job": j, "steps": steps.iter().map(|s| if a["whole"] == true && !phone { json!(s) } else { short(json!(s)) }).collect::<Vec<_>>() })
            }
            "add" => {
                let folders: Vec<PathBuf> = serde_json::from_value(a["folders"].clone()).unwrap_or_default();
                // The phone may use folders that were picked on this computer before, and no others.
                if phone {
                    if !s("chat").is_empty() && !self.db().granted(super::CHATS)? {
                        return Err("Jobs in chats are switched off on the computer.".into());
                    }
                    let known: Vec<PathBuf> = self.db().jobs()?.into_iter().flat_map(|j| j.folders).collect();
                    if folders.iter().any(|f| !known.contains(f)) {
                        return Err("Pick that folder on the computer once first.".into());
                    }
                }
                let j = self.add(s("goal"), &folders, a["maxSteps"].as_i64(), a["plan"].as_str())?;
                if !s("chat").is_empty() {
                    self.db().in_chat(&j.id, s("chat"))?;
                    (self.tell)(&j.id);
                }
                json!(self.db().job(&j.id)?)
            }
            "begin" => json!(self.begin(s("job"))?),
            "act" => json!(self.act(s("job"), s("action"), &a["args"], s("label"))?),
            // The picture a step took, for a model that can see. Its place is read from the saved step, never from the caller.
            "picture" => {
                use base64::Engine;
                let st = self.db().step(step()?)?;
                let file = serde_json::from_str::<Value>(&st.result).ok().filter(|_| st.action == "app.picture").and_then(|v| v["file"].as_str().map(PathBuf::from)).ok_or("There is no picture.")?;
                let bytes = std::fs::read(file).map_err(|_| "The picture is gone. Take a new one.")?;
                json!(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
            }
            "answer" => json!(self.answer(step()?, a["yes"] == true, s("say"))?),
            "undo" => json!(self.undo(step()?)?),
            "stop" => {
                // No id: the one Stop, for everything.
                let ids: Vec<String> = if s("job").is_empty() { self.db().jobs()?.into_iter().filter(|j| ["working", "asking", "paused"].contains(&j.state.as_str())).map(|j| j.id).collect() } else { vec![s("job").into()] };
                for id in ids {
                    self.stop(&id)?;
                }
                Value::Null
            }
            "finish" => {
                self.finish(s("job"), a["ok"] == true, s("answer"))?;
                Value::Null
            }
            "told" => {
                self.db().told(s("job"), a["at"].as_i64().unwrap_or(now))?;
                (self.tell)(s("job"));
                Value::Null
            }
            "memo" => {
                self.db().memo(s("job"), s("memo"))?;
                Value::Null
            }
            "forget" => {
                if !super::db::OVER.contains(&self.db().job(s("job"))?.state.as_str()) {
                    return Err("Stop the job first.".into());
                }
                self.db().forget(s("job"))?;
                (self.tell)(s("job"));
                Value::Null
            }
            "allowed" => {
                let db = self.db();
                let (on, grants): (Vec<String>, Vec<String>) = db.grants()?.into_iter().partition(|g| g.starts_with("on:"));
                json!({ "grants": grants, "closed": db.closed()?, "phone": on.iter().any(|x| x == PHONE), "screen": on.iter().any(|x| x == SCREEN), "plans": on.iter().any(|x| x == PLANS), "chats": on.iter().any(|x| x == CHATS) })
            }
            "switch" => {
                let name = match s("name") {
                    "phone" => PHONE,
                    "screen" => SCREEN,
                    "plans" => PLANS,
                    "chats" => CHATS,
                    _ => return Err("There is no such switch.".into()),
                };
                if a["on"] == true { self.db().grant(name, now)? } else { self.db().take_back(name)? }
                Value::Null
            }
            "takeBack" => {
                self.db().take_back(s("scope"))?;
                Value::Null
            }
            "close" => {
                self.db().close(s("name"), a["on"] == true)?;
                Value::Null
            }
            "servers" | "tools" | "server.add" | "server.remove" | "server.switch" => self.hands.servers(op, a)?,
            "plans" => json!(self.db().plans()?),
            "plan" => {
                self.db().plan(s("id"), &a["body"], a["next"].as_i64(), a["on"] == true)?;
                (self.tell)("");
                Value::Null
            }
            // A suggestion the user said yes to becomes a job, once.
            "plan.pick" => {
                let p = self.db().plans()?.into_iter().find(|p| p["id"] == s("id") && p["body"]["suggested"] == true).ok_or("That is not there any more.")?;
                let folders: Vec<PathBuf> = serde_json::from_value(p["body"]["folders"].clone()).unwrap_or_default();
                let j = self.add(p["body"]["goal"].as_str().unwrap_or(""), &folders, None, None)?;
                self.db().unplan(s("id"))?;
                json!(j)
            }
            "unplan" => {
                self.db().unplan(s("id"))?;
                (self.tell)("");
                Value::Null
            }
            _ => return Err("Monk AI does not know that.".into()),
        })
    }
}

// Off the main thread: a step can wait for a program or a page.
#[tauri::command(async)]
pub fn agent_do(agent: State<'_, std::sync::Arc<Agent>>, op: String, args: Value) -> Result<Value, String> {
    let _work = crate::updates::work();
    agent.ask(&op, &args, false)
}
