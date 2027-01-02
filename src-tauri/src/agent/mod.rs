// The bigger agent (owner, 2027-01-01): jobs in any program or site. The work loop runs in the window (src/agent/job.ts),
// which only hides when it is closed. Everything a job does goes through act() here: the gate decides, the step is saved
// before it runs, and a yes runs exactly what was shown.
pub mod apps;
pub mod commands;
pub mod db;
pub mod folder;
pub mod gate;
#[cfg(target_os = "macos")]
pub mod mac;
pub mod mcp;
pub mod ops;
mod proxy;
pub mod site;
#[cfg(windows)]
pub mod space;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod ways;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use db::{Db, Job, Step};
use gate::{Need, Seen};

const MAX_STEPS: i64 = 60;
const RESULT_MAX: usize = 12_000;
// Switches, kept with what the user allowed. CHATS and PHONE are on at first (db.rs), the others off.
pub const SCREEN: &str = "on:screen";
pub const PHONE: &str = "on:phone";
// A message in a chat can become a job.
pub const CHATS: &str = "on:chats";
pub const PLANS: &str = "on:plans";

// What a step did. outside: its text was written by someone else. changed: files of the project are different now.
#[derive(Default, Debug)]
pub struct Did {
    pub text: String,
    pub outside: bool,
    pub changed: bool,
}

// The ways into programs and sites. facts() reads the real window, button or page, so the gate never has to trust the model.
pub trait Hands: Send + Sync {
    // Fills in name and kind of the thing meant, and returns the program and title of its window.
    fn facts(&self, action: &str, args: &mut Value) -> Result<Option<(String, String)>, String>;
    fn host(&self) -> String;
    // What the user closed to jobs, so a redirect cannot lead there.
    fn closed(&self, _closed: &[String]) {}
    // A job is over: its programs close. Says what could not be closed.
    fn done(&self) -> String {
        String::new()
    }
    // Must check again that the thing is still the one in args, because a yes can take a while.
    fn go(&self, action: &str, args: &Value, folder: Option<&Path>, stop: &dyn Fn() -> bool) -> Result<Did, String>;
    // The tool servers the user added (MCP): list, add, remove, switch on or off, and their tools.
    fn servers(&self, _op: &str, _a: &Value) -> Result<Value, String> {
        Err("There are no tool servers here.".into())
    }
    // Monk AI is closing: nothing it started stays behind.
    fn quit(&self) {}
    // Delete everything on this computer: sign-ins on websites and the tool servers with their keys.
    fn wipe(&self) -> Result<(), String> {
        Ok(())
    }
}

pub struct Agent {
    db: Mutex<Db>,
    hands: Box<dyn Hands>,
    // Jobs being stopped, so a long step notices.
    stopped: Mutex<HashSet<String>>,
    tell: Box<dyn Fn(&str) + Send + Sync>,
    now: fn() -> i64,
}

fn cut(s: &str) -> String {
    if s.chars().count() <= RESULT_MAX { s.into() } else { format!("{}\n[Cut here.]", s.chars().take(RESULT_MAX).collect::<String>()) }
}

// The words on the card come from the real button, never from what the model or a page says it is.
fn said(action: &str, args: &Value, host: &str) -> Option<String> {
    let t = |k: &str, n: usize| args[k].as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(n).collect::<String>();
    args["name"].as_str()?;
    let name = if t("name", 80).is_empty() { "something without a name".to_string() } else { format!("“{}”", t("name", 80)) };
    let thing = format!("{} {name}", t("kind", 20)).trim().to_string();
    let program = t("program", 40).trim_end_matches(".exe").to_string();
    let place = match (action.starts_with("site."), program.is_empty(), host.is_empty()) {
        (true, _, false) => format!(" on {host}"),
        (false, false, _) => format!(" in {program}"),
        _ => String::new(),
    };
    match action {
        "app.press" | "site.press" => Some(format!("Press {thing}{place}")),
        "app.type" | "site.type" => Some(format!("Type “{}” into {thing}{place}", t("text", 60))),
        "app.key" => Some(format!("Press the key {}{place}", t("name", 40))),
        "app.click" => Some(format!("Click {thing}{place}")),
        _ => None,
    }
}

impl Agent {
    // tell: a job changed, for the window and a listening phone.
    pub fn new(db: Db, hands: Box<dyn Hands>, tell: Box<dyn Fn(&str) + Send + Sync>, now: fn() -> i64) -> Agent {
        Agent { db: Mutex::new(db), hands, stopped: Default::default(), tell, now }
    }
    pub fn db(&self) -> std::sync::MutexGuard<'_, Db> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add(&self, goal: &str, folders: &[PathBuf], max_steps: Option<i64>, plan: Option<&str>) -> Result<Job, String> {
        let goal = goal.trim();
        if goal.is_empty() {
            return Err("Say what the job is.".into());
        }
        for f in folders {
            folder::small(f)?;
        }
        let id: String = crate::keys::new_key()[..8].iter().map(|b| format!("{b:02x}")).collect();
        let j = self.db().add(&id, goal, folders, max_steps.unwrap_or(MAX_STEPS).clamp(1, 500), plan, (self.now)())?;
        (self.tell)(&id);
        Ok(j)
    }

    // Not one that waits for a model, which would hold sleep off for ever.
    pub fn working(&self) -> bool {
        self.db().jobs().is_ok_and(|all| all.iter().any(|j| j.state == "working" && (self.now)() - j.updated < 900_000))
    }

    pub fn quit(&self) {
        self.hands.quit();
    }

    // Delete everything. all: asked on this computer; the phone takes the jobs, never this computer's own sign-ins and keys.
    pub fn wipe(&self, all: bool) -> Result<(), String> {
        let live: Vec<String> = self.db().jobs()?.into_iter().filter(|j| !db::OVER.contains(&j.state.as_str())).map(|j| j.id).collect();
        for id in live {
            self.stop(&id)?;
        }
        ways::clear_pictures();
        let hands = if all { self.hands.wipe() } else { Ok(()) };
        let db = self.db();
        db.wipe(all)?;
        self.hands.closed(&db.closed()?);
        drop(db);
        (self.tell)("");
        hands
    }

    pub fn begin(&self, id: &str) -> Result<Job, String> {
        {
            let db = self.db();
            if db.jobs()?.iter().any(|j| j.id != id && j.state == "working") {
                return Err("Another job is working. This one waits.".into());
            }
            db.set_state(id, "working", (self.now)())?;
        }
        (self.tell)(id);
        self.db().job(id)
    }

    pub fn stop(&self, id: &str) -> Result<(), String> {
        self.stopped.lock().unwrap_or_else(|e| e.into_inner()).insert(id.into());
        self.db().finish(id, "stopped", "", (self.now)())?;
        // Waits for the step that is running, which ends by itself now.
        self.close_up(id);
        (self.tell)(id);
        Ok(())
    }

    // Another job in the middle of its work may still need the programs that are open.
    fn close_up(&self, id: &str) -> String {
        let needed = self.db().jobs().is_ok_and(|all| all.iter().any(|j| j.id != id && ["working", "asking", "paused"].contains(&j.state.as_str())));
        if needed { String::new() } else { self.hands.done() }
    }

    pub fn finish(&self, id: &str, ok: bool, answer: &str) -> Result<(), String> {
        let left = self.close_up(id);
        self.db().finish(id, if ok { "done" } else { "failed" }, &cut(&format!("{answer}{left}")), (self.now)())?;
        (self.tell)(id);
        Ok(())
    }

    // One step the model asked for. The answer is the saved step: done, failed, or waiting for a yes.
    pub fn act(&self, job: &str, action: &str, args: &Value, label: &str) -> Result<Step, String> {
        let j = self.db().job(job)?;
        if j.state != "working" {
            return Err("This job is not working now.".into());
        }
        let steps = self.db().steps(job)?;
        if steps.len() as i64 >= j.max_steps {
            return Err("This job has used all its steps.".into());
        }
        if steps.iter().any(|s| s.state == "waiting" || s.state == "started") {
            return Err("The step before this one is not finished.".into());
        }
        let mut args = if args.is_object() { args.clone() } else { json!({}) };
        let (need, why_not) = match self.judge(&j, action, &mut args) {
            Ok(n) => (n, String::new()),
            Err(e) => (Need::Never(""), e),
        };
        let now = (self.now)();
        let (state, why, scope) = match &need {
            Need::Free => ("started", "", None),
            Need::Once(s) if self.db().granted(s)? => ("started", "", Some(s.as_str())),
            Need::Once(s) => ("waiting", "first", Some(s.as_str())),
            Need::Every(w) => ("waiting", *w, None),
            Need::Never(w) => ("failed", *w, None),
        };
        let label = said(action, &args, &self.hands.host()).unwrap_or_else(|| label.to_string());
        let id = self.db().add_step(job, action, &args, &label, state, why, scope, now)?;
        match state {
            "started" => self.carry_out(&j, id)?,
            "waiting" => {
                self.db().set_state(job, "asking", now)?;
            }
            _ => {
                let said = if why_not.is_empty() { why } else { &why_not };
                self.db().move_step(id, "failed", "failed", said)?;
            }
        }
        (self.tell)(job);
        self.db().step(id)
    }

    fn judge(&self, j: &Job, action: &str, args: &mut Value) -> Result<Need, String> {
        let mut folder = None;
        if ["files.", "git.", "project.", "cmd."].iter().any(|p| action.starts_with(p)) {
            let (real, root) = folder::place(&j.folders, args["path"].as_str().unwrap_or("."))?;
            if action == "files.move" {
                let (to, _) = folder::place(&j.folders, args["to"].as_str().unwrap_or(""))?;
                args["to"] = json!(to);
            }
            // Nobody is asked about a file that is not there.
            if ["files.delete", "files.move", "files.edit"].contains(&action) && !real.exists() {
                return Err("There is no such file.".into());
            }
            args["path"] = json!(real);
            folder = Some(root.display().to_string());
        }
        if action == "folder.use" {
            let name = args["name"].as_str().unwrap_or("");
            let whole = folder::spaced(&format!("{name}{}", args["rest"].as_str().unwrap_or("")));
            let p = folder::find(whole.as_deref().unwrap_or(name))?;
            folder = Some(p.display().to_string());
            args["path"] = json!(p);
        }
        let app = if ["app.", "apps.", "site."].iter().any(|p| action.starts_with(p)) { self.hands.facts(action, args)? } else { None };
        if let Some((exe, _)) = &app {
            args["program"] = json!(exe.to_lowercase());
        }
        if ["app.picture", "app.click"].contains(&action) && !self.db().granted(SCREEN)? {
            return Err("Looking at the screen is switched off.".into());
        }
        let closed = self.db().closed()?;
        self.hands.closed(&closed);
        let host = self.hands.host();
        Ok(gate::need(action, args, folder.as_deref(), app.as_ref().map(|(a, b)| (a.as_str(), b.as_str())), &Seen { sources: &j.sources, changed: j.changed, host: &host, blocked: &closed }))
    }

    // The user's answer to a waiting step, from this computer or the phone.
    // say: what the user typed instead. It is never a yes, whatever it says: the step does not run, and the model reads the words.
    pub fn answer(&self, id: i64, yes: bool, say: &str) -> Result<Step, String> {
        let s = self.db().step(id)?;
        let j = self.db().job(&s.job)?;
        let say = cut(say.trim());
        let yes = yes && say.is_empty();
        let question = s.action == "ask.user";
        if question && yes {
            return Err("Pick an answer or type one.".into());
        }
        let to = if yes { "started" } else if question && !say.is_empty() { "done" } else { "refused" };
        let words = if yes { String::new() } else if say.is_empty() { "The user said no to this step.".into() } else { format!("The user answered: {say}") };
        if !self.db().move_step(id, "waiting", to, &words)? {
            return Err("That was already answered.".into());
        }
        // One job works at a time: this one goes on after the other.
        let other = self.db().jobs()?.iter().any(|o| o.id != s.job && o.state == "working");
        self.db().set_state(&s.job, if other { "paused" } else { "working" }, (self.now)())?;
        if yes {
            if let Some(scope) = s.scope.as_deref() {
                self.db().grant(scope, (self.now)())?;
            }
            // The window may have moved on while the question was open: judged once more, and only "no" counts now.
            let mut args = s.args.clone();
            match self.judge(&j, &s.action, &mut args) {
                Ok(Need::Never(w)) => drop(self.db().move_step(id, "started", "failed", w)?),
                Err(e) => drop(self.db().move_step(id, "started", "failed", &e)?),
                Ok(_) if args["name"] != s.args["name"] || args["kind"] != s.args["kind"] => drop(self.db().move_step(id, "started", "failed", "The window changed while Monk AI waited. Look again.")?),
                Ok(_) => self.carry_out(&j, id)?,
            }
        }
        (self.tell)(&s.job);
        self.db().step(id)
    }

    fn carry_out(&self, j: &Job, id: i64) -> Result<(), String> {
        let s = self.db().step(id)?;
        let stop = || self.stopped.lock().unwrap_or_else(|e| e.into_inner()).contains(&j.id);
        let did = if stop() { Err("Stopped.".into()) } else { self.run(j, &s, &stop) };
        // Read after the step, when a new site is open.
        let from = match s.action.split('.').next().unwrap_or("") {
            "app" => s.args["program"].as_str().map(|p| format!("app:{p}")),
            "site" => Some(format!("site:{}", self.hands.host())),
            "mcp" => s.args["server"].as_str().map(|m| format!("mcp:{m}")),
            "github" => Some("github".into()),
            "cmd" => Some("cmd".into()),
            "files" if did.is_ok() => Some(gate::FILES.into()),
            _ => None,
        };
        let db = self.db();
        match did {
            Ok(d) => {
                db.mark(&j.id, from.as_deref().filter(|_| d.outside), d.changed)?;
                // The project is different now, so an earlier yes to run its tests is over, for later jobs too.
                if d.changed {
                    for f in &j.folders {
                        db.take_back(&format!("test:{}", f.display()))?;
                    }
                }
                db.move_step(id, "started", "done", &cut(&d.text))?;
            }
            Err(e) => {
                // What a page or program said in an error is text from outside too.
                db.mark(&j.id, from.as_deref(), false)?;
                db.move_step(id, "started", "failed", &cut(&e))?;
            }
        }
        Ok(())
    }

    fn run(&self, j: &Job, s: &Step, stop: &dyn Fn() -> bool) -> Result<Did, String> {
        let t = |k: &str| s.args[k].as_str().unwrap_or("");
        let n = |k: &str, d: u64| s.args[k].as_u64().or_else(|| t(k).parse().ok()).unwrap_or(d) as usize;
        let p = PathBuf::from(t("path"));
        let read = |text: String| Ok(Did { text, ..Default::default() });
        let words = |text: String| Ok(Did { text, outside: true, ..Default::default() });
        let plan = match s.action.as_str() {
            "folder.use" => {
                // The newest one first: names without a folder are looked up there.
                let mut all = self.db().job(&j.id)?.folders;
                all.retain(|f| *f != p);
                all.insert(0, p.clone());
                self.db().folders(&j.id, &all)?;
                return read(folder::list(&p)?);
            }
            // Nothing to undo: an empty folder changes no file.
            "files.folder" => {
                if p.exists() {
                    return Err("That is there already.".into());
                }
                // A small model made a folder called "ideas.md" for a note.
                if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.len() < 6 && e.chars().all(|c| c.is_ascii_alphabetic())) {
                    return Err("That is the name of a file. Write the file instead.".into());
                }
                std::fs::create_dir_all(&p).map_err(|e| e.to_string())?;
                return read("Made the folder.".into());
            }
            "files.list" => return read(folder::list(&p)?),
            "files.search" => return words(folder::search(&p, t("query"))?),
            "files.read" => return words(folder::read(&p, n("from", 1), n("lines", 200).min(400))?),
            "files.write" => folder::plan_write(&p, t("text"))?,
            "files.add" => folder::plan_add(&p, t("text"))?,
            "files.edit" => folder::plan_edit(&p, t("old"), t("new"))?,
            "files.move" => folder::plan_move(&p, Path::new(t("to")))?,
            "files.delete" => folder::plan_delete(&p)?,
            _ => {
                let root = folder::place(&j.folders, t("path")).ok().map(|(_, r)| r);
                return self.hands.go(&s.action, &s.args, root.as_deref(), stop);
            }
        };
        // No copy, no change.
        self.db().keep(s.id, &plan.keep)?;
        Ok(Did { text: plan.go()?, changed: true, ..Default::default() })
    }

    pub fn undo(&self, id: i64) -> Result<Step, String> {
        let db = self.db();
        let s = db.step(id)?;
        let kept = db.kept(id)?;
        if s.state != "done" || kept.is_empty() {
            return Err("There is nothing to undo.".into());
        }
        folder::undo(&kept)?;
        db.move_step(id, "done", "undone", &s.result)?;
        db.step(id)
    }
}

// For the app itself. A file that does not open under this key is set aside, never deleted, like the synced copy.
pub fn open(app: &tauri::AppHandle, dir: &Path, key: &crate::crypto::Key, vault: crate::keys::OsVault) -> Result<Agent, String> {
    use tauri::Emitter;
    let file = dir.join("agent.db");
    let db = match Db::open(&file, key) {
        Ok(d) => d,
        Err(_) => {
            std::fs::rename(&file, dir.join(format!("agent-old-{}.db", crate::now_ms()))).map_err(|e| e.to_string())?;
            Db::open(&file, key)?
        }
    };
    let ways = ways::Ways { mcp: mcp::Mcp::new(dir.into(), Box::new(vault)), site: site::Site::new(app.clone(), dir.into()) };
    let app = app.clone();
    Ok(Agent::new(db, Box::new(ways), Box::new(move |id| drop(app.emit("jobs", id))), crate::now_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A program with two buttons. Counts what was really pressed.
    struct Fake(Arc<AtomicUsize>, Arc<Mutex<String>>);
    impl Hands for Fake {
        fn facts(&self, _: &str, args: &mut Value) -> Result<Option<(String, String)>, String> {
            args["name"] = json!(*self.1.lock().unwrap());
            Ok(Some(("gimp.exe".into(), "Picture".into())))
        }
        fn host(&self) -> String {
            "example.org".into()
        }
        fn go(&self, action: &str, _: &Value, _: Option<&Path>, _: &dyn Fn() -> bool) -> Result<Did, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Did { text: "ok".into(), outside: ["site.read", "app.look"].contains(&action), ..Default::default() })
        }
    }
    struct Set {
        a: Agent,
        pressed: Arc<AtomicUsize>,
        button: Arc<Mutex<String>>,
        dir: PathBuf,
        file: PathBuf,
    }
    fn open(file: &Path, pressed: &Arc<AtomicUsize>, button: &Arc<Mutex<String>>) -> Agent {
        Agent::new(Db::open(file, &[3u8; 32]).unwrap(), Box::new(Fake(pressed.clone(), button.clone())), Box::new(|_| ()), || 1)
    }
    fn set() -> Set {
        let (pressed, button) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new("Bold".to_string())));
        let file = folder::tests::dir().join("agent.db");
        Set { a: open(&file, &pressed, &button), pressed, button, dir: folder::tests::dir(), file }
    }
    fn start(s: &Set) -> String {
        let j = s.a.add("a job", &[s.dir.clone()], None, None).unwrap();
        s.a.begin(&j.id).unwrap();
        j.id
    }

    #[test]
    fn asks_the_first_time_and_undo_works() {
        let s = set();
        let j = start(&s);
        let w = json!({ "path": "a.txt", "text": "hi" });
        let st = s.a.act(&j, "files.write", &w, "Write a.txt").unwrap();
        assert_eq!((st.state.as_str(), s.dir.join("a.txt").exists()), ("waiting", false));
        assert!(s.a.act(&j, "files.list", &json!({}), "").is_err(), "nothing runs while a question is open");
        let st = s.a.answer(st.id, true, "").unwrap();
        assert_eq!((st.state.as_str(), st.undo), ("done", true));
        assert!(s.a.answer(st.id, true, "").is_err(), "one yes, one run");
        let again = s.a.act(&j, "files.write", &json!({ "path": "b.txt", "text": "x" }), "").unwrap();
        assert_eq!(again.state, "done");
        s.a.undo(st.id).unwrap();
        assert!(!s.dir.join("a.txt").exists() && s.dir.join("b.txt").exists());
        // Its own change makes the next test run ask each time.
        assert_eq!(s.a.act(&j, "project.test", &json!({}), "").unwrap().state, "waiting");
    }

    #[test]
    fn a_no_runs_nothing_and_stop_ends_the_question() {
        let s = set();
        let j = start(&s);
        let st = s.a.act(&j, "app.press", &json!({}), "").unwrap();
        assert_eq!(s.a.answer(st.id, false, "").unwrap().state, "refused");
        let st = s.a.act(&j, "app.press", &json!({}), "").unwrap();
        s.a.stop(&j).unwrap();
        assert!(s.a.answer(st.id, true, "").is_err());
        assert_eq!(s.pressed.load(Ordering::SeqCst), 0);
        assert!(s.a.act(&j, "files.list", &json!({}), "").is_err());
    }

    #[test]
    fn outside_text_ends_earlier_permissions() {
        let s = set();
        let j = start(&s);
        let st = s.a.act(&j, "app.press", &json!({}), "").unwrap();
        s.a.answer(st.id, true, "").unwrap();
        assert_eq!(s.a.act(&j, "app.press", &json!({}), "").unwrap().state, "done");
        assert_eq!(s.a.act(&j, "site.read", &json!({}), "").unwrap().state, "done");
        assert_eq!(s.a.act(&j, "app.press", &json!({}), "").unwrap().state, "waiting");
    }

    #[test]
    fn reading_a_program_does_not_close_that_program() {
        let s = set();
        let j = start(&s);
        let st = s.a.act(&j, "app.look", &json!({}), "").unwrap();
        s.a.answer(st.id, true, "").unwrap();
        assert_eq!(s.a.db().job(&j).unwrap().sources, ["app:gimp.exe"]);
        assert_eq!(s.a.act(&j, "app.press", &json!({}), "").unwrap().state, "done");
        assert_eq!(s.a.act(&j, "files.write", &json!({ "path": "a.txt", "text": "x" }), "").unwrap().why, "This job read text from outside, so Monk AI asks each time.");
    }

    #[test]
    fn the_card_names_the_real_button() {
        let a = json!({ "name": "Buy  now", "kind": "button", "program": "shop.exe", "text": "hi" });
        assert_eq!(said("app.press", &a, "").unwrap(), "Press button “Buy now” in shop");
        assert_eq!(said("site.press", &a, "shop.org").unwrap(), "Press button “Buy now” on shop.org");
        assert_eq!(said("app.type", &a, "").unwrap(), "Type “hi” into button “Buy now” in shop");
        assert_eq!(said("app.click", &json!({ "name": "" }), "").unwrap(), "Click something without a name");
        assert_eq!(said("files.write", &a, ""), None);
    }

    #[test]
    fn delete_everything_takes_the_jobs() {
        let s = set();
        let add = || s.a.ask("add", &json!({ "goal": "read my rent", "folders": [], "chat": "c1" }), false).unwrap()["id"].clone();
        let chats = || s.a.ask("allowed", &json!({}), false).unwrap()["chats"] == true;
        s.a.ask("begin", &json!({ "job": add() }), false).unwrap();
        s.a.ask("switch", &json!({ "name": "chats", "on": false }), false).unwrap();
        s.a.ask("close", &json!({ "name": "shop.org", "on": true }), false).unwrap();
        s.a.wipe(false).unwrap();
        assert_eq!(s.a.ask("jobs", &json!({}), false).unwrap(), json!([]));
        assert!(!chats(), "the phone does not change what this computer allows");
        add();
        s.a.wipe(true).unwrap();
        assert_eq!(s.a.ask("jobs", &json!({}), false).unwrap(), json!([]));
        assert!(chats() && s.a.ask("allowed", &json!({}), false).unwrap()["closed"] == json!([]));
    }

    #[test]
    fn the_phone_may_only_do_what_it_is_allowed() {
        let s = set();
        assert!(s.a.ask("jobs", &json!({}), true).is_ok(), "on at first");
        s.a.ask("switch", &json!({ "name": "phone", "on": false }), false).unwrap();
        assert!(s.a.ask("jobs", &json!({}), true).is_err(), "off when switched off");
        s.a.ask("switch", &json!({ "name": "phone", "on": true }), false).unwrap();
        for op in ["switch", "act", "takeBack", "close", "begin", "plan", "allowed"] {
            assert!(s.a.ask(op, &json!({}), true).is_err(), "{op}");
        }
        let new = json!({ "goal": "x", "folders": [s.dir] });
        assert!(s.a.ask("add", &new, true).is_err(), "a folder never picked here");
        let j = s.a.ask("add", &new, false).unwrap();
        assert!(s.a.ask("add", &new, true).is_ok());
        s.a.ask("begin", &json!({ "job": j["id"] }), false).unwrap();
        let st = s.a.ask("act", &json!({ "job": j["id"], "action": "app.press", "label": "Press Bold" }), false).unwrap();
        assert_eq!(s.a.ask("jobs", &json!({}), true).unwrap().as_array().unwrap().iter().filter(|j| j["asks"]["label"].as_str().is_some_and(|l| l.starts_with("Press") && l.contains("Bold"))).count(), 1);
        assert_eq!(s.a.ask("answer", &json!({ "step": st["id"], "yes": true }), true).unwrap()["state"], "done");
        assert!(s.a.ask("act", &json!({ "job": j["id"], "action": "app.click" }), false).unwrap()["result"].as_str().unwrap().contains("switched off"));
        s.a.ask("stop", &json!({}), true).unwrap();
        assert_eq!(s.a.ask("job", &json!({ "job": j["id"] }), true).unwrap()["job"]["state"], "stopped");
    }

    #[test]
    fn a_suggestion_becomes_a_job_once() {
        let s = set();
        s.a.ask("plan", &json!({ "id": "p", "body": { "goal": "tidy", "folders": [s.dir], "suggested": true }, "on": false }), false).unwrap();
        assert_eq!(s.a.ask("plan.pick", &json!({ "id": "p" }), false).unwrap()["goal"], "tidy");
        assert!(s.a.ask("plan.pick", &json!({ "id": "p" }), false).is_err());
    }

    #[test]
    fn a_button_that_changed_while_asking_is_not_pressed() {
        let s = set();
        let j = start(&s);
        let st = s.a.act(&j, "app.press", &json!({ "name": "the model says Bold" }), "").unwrap();
        assert_eq!(st.args["name"], "Bold");
        *s.button.lock().unwrap() = "Italic".into();
        assert_eq!(s.a.answer(st.id, true, "").unwrap().state, "failed");
        assert_eq!(s.pressed.load(Ordering::SeqCst), 0);
    }

    // The pass mark for jobs: ten steps, closed in the middle, and nothing twice.
    #[test]
    fn a_ten_step_job_goes_on_after_a_restart() {
        let s = set();
        let j = start(&s);
        s.a.db().grant(&format!("edit:{}", s.dir.display()), 1).unwrap();
        for i in 0..5 {
            assert_eq!(s.a.act(&j, "files.write", &json!({ "path": format!("{i}.txt"), "text": "x" }), "").unwrap().state, "done");
        }
        // Cut off in the middle of the sixth.
        let sixth = s.a.db().add_step(&j, "app.press", &json!({}), "", "started", "", None, 1).unwrap();
        s.a.db().memo(&j, "{\"at\":6}").unwrap();
        let a = open(&s.file, &s.pressed, &s.button);
        let job = a.db().job(&j).unwrap();
        assert_eq!((job.state.as_str(), job.memo.as_str()), ("paused", "{\"at\":6}"));
        assert_eq!(a.db().step(sixth).unwrap().state, "unknown");
        a.begin(&j).unwrap();
        for i in 6..10 {
            assert_eq!(a.act(&j, "files.write", &json!({ "path": format!("{i}.txt"), "text": "x" }), "").unwrap().state, "done");
        }
        a.finish(&j, true, "Done").unwrap();
        assert_eq!(s.pressed.load(Ordering::SeqCst), 0, "the cut-off step was not run again");
        assert_eq!(a.db().steps(&j).unwrap().iter().filter(|x| x.state == "done").count(), 9);
        assert!(crate::store::keyed(&s.file, &[4u8; 32]).is_err(), "sealed");
    }

    #[test]
    fn whole_home_is_too_big_and_steps_run_out() {
        let s = set();
        let home = PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap());
        assert!(s.a.add("x", &[home], None, None).is_err());
        let j = s.a.add("x", &[s.dir.clone()], Some(1), None).unwrap().id;
        s.a.begin(&j).unwrap();
        s.a.act(&j, "files.list", &json!({}), "").unwrap();
        assert!(s.a.act(&j, "files.list", &json!({}), "").is_err());
    }

    // For bench/job.bench.ts in the phone's code: a real model works on the real gate, files and saved jobs.
    // AGENT_PORT=8191 cargo test agent::tests::serve -- --ignored
    #[tokio::test]
    #[ignore]
    async fn serve() {
        let s = set();
        let a = Arc::new(s.a);
        let go = move |body: String| {
            let a = a.clone();
            async move {
                let v: Value = serde_json::from_str(&body).unwrap();
                let r = tokio::task::spawn_blocking(move || a.ask(v["op"].as_str().unwrap(), &v["args"], false)).await.unwrap();
                json!(r.map_or_else(|e| json!({ "error": e }), |got| json!({ "got": got }))).to_string()
            }
        };
        let at = format!("127.0.0.1:{}", std::env::var("AGENT_PORT").unwrap());
        axum::serve(tokio::net::TcpListener::bind(at).await.unwrap(), axum::Router::new().route("/", axum::routing::post(go))).await.unwrap();
    }

    #[test]
    fn typed_words_are_never_a_yes() {
        let set = set();
        let (a, dir) = (&set.a, set.dir.clone());
        std::fs::write(dir.join("a.txt"), "1").unwrap();
        let j = a.add("Clean up", &[dir.clone()], None, None).unwrap();
        a.begin(&j.id).unwrap();
        for words in ["ok but only the copy", "yes", "Delete"] {
            let s = a.act(&j.id, "files.delete", &json!({ "path": "a.txt" }), "Delete a.txt").unwrap();
            assert_eq!(s.state, "waiting");
            // Even together with a yes.
            let s = a.answer(s.id, true, words).unwrap();
            assert_eq!((s.state.as_str(), s.result), ("refused", format!("The user answered: {words}")));
            assert!(dir.join("a.txt").exists());
        }
        let q = a.act(&j.id, "ask.user", &json!({ "question": "Which one?" }), "Which one?").unwrap();
        assert!(a.answer(q.id, true, "").is_err(), "a question has no yes");
        let q = a.answer(q.id, false, "The second").unwrap();
        assert_eq!((q.state.as_str(), q.result.as_str()), ("done", "The user answered: The second"));
        assert_eq!(a.db().job(&j.id).unwrap().state, "working");
    }

    #[test]
    fn a_folder_with_spaces_is_found_in_a_sentence() {
        let set = set();
        let (a, dir) = (&set.a, set.dir.clone());
        let real = dir.join("my real folder");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("trip one.md"), "x").unwrap();
        let all = real.display().to_string();
        let at = all.find("my real").unwrap() + 2;
        for (name, rest) in [(all.as_str(), ""), (&all[..at], &format!("{}, please", &all[at..])), (all.as_str(), " and sort them"), (&all[..at], &format!("{}/trip one.md to a", &all[at..]))] {
            let j = a.add("x", &[], None, None).unwrap();
            a.begin(&j.id).unwrap();
            let s = a.act(&j.id, "folder.use", &json!({ "name": name, "rest": rest }), "").unwrap();
            assert_eq!((s.state.as_str(), s.args["path"].as_str()), ("waiting", Some(all.as_str())), "{name}|{rest}");
            a.stop(&j.id).unwrap();
        }
        assert!(folder::spaced("//server/share x").is_none() && folder::spaced("downloads").is_none());
    }

    #[test]
    fn a_folder_is_used_after_a_yes() {
        let set = set();
        let (a, dir) = (&set.a, set.dir.clone());
        let j = a.add("Read my list", &[], None, None).unwrap();
        a.begin(&j.id).unwrap();
        std::fs::write(dir.join("list.txt"), "milk").unwrap();
        assert_eq!(a.act(&j.id, "files.read", &json!({ "path": "list.txt" }), "").unwrap().state, "failed");
        for big in [dirs::home_dir().unwrap().display().to_string(), "C:\\".into(), "/".into(), "..".into(), "secrets".into()] {
            assert_eq!(a.act(&j.id, "folder.use", &json!({ "name": big }), "").unwrap().state, "failed", "{big}");
        }
        let s = a.act(&j.id, "folder.use", &json!({ "name": dir }), "").unwrap();
        assert_eq!(s.state, "waiting");
        assert!(a.db().job(&j.id).unwrap().folders.is_empty());
        assert!(a.answer(s.id, true, "").unwrap().result.contains("list.txt"));
        assert!(a.act(&j.id, "files.read", &json!({ "path": "list.txt" }), "").unwrap().result.contains("milk"));
        assert_eq!(a.act(&j.id, "files.folder", &json!({ "path": "../out" }), "").unwrap().state, "failed");
        let s = a.act(&j.id, "files.folder", &json!({ "path": "new" }), "").unwrap();
        assert!(s.state == "waiting" && !dir.join("new").exists());
        a.answer(s.id, true, "").unwrap();
        assert!(dir.join("new").is_dir());
        assert_eq!(a.act(&j.id, "files.folder", &json!({ "path": "ideas.md" }), "").unwrap().state, "failed");
        std::fs::write(dir.join("zz.txt"), "milk\r\neggs").unwrap();
        let s = a.act(&j.id, "files.add", &json!({ "path": "zz.txt", "text": "butter" }), "").unwrap();
        let s = if s.state == "waiting" { a.answer(s.id, true, "").unwrap() } else { s };
        assert_eq!(std::fs::read_to_string(dir.join("zz.txt")).unwrap(), "milk\r\neggs\r\nbutter\r\n");
        assert!(s.result.contains("It now says") && !s.result.contains("gone"), "{}", s.result);
        let s = a.act(&j.id, "files.write", &json!({ "path": "zz.txt", "text": "butter\n" }), "").unwrap();
        assert!(s.result.contains("gone now: milk | eggs."), "{}", s.result);
        a.undo(s.id).unwrap();
        assert!(std::fs::read_to_string(dir.join("zz.txt")).unwrap().starts_with("milk"));
        assert_eq!(a.act(&j.id, "files.delete", &json!({ "path": "gone.txt" }), "").unwrap().state, "failed");
        let found = |q: &str| a.act(&j.id, "files.search", &json!({ "path": ".", "query": q }), "").unwrap().result;
        assert!(found("milk").starts_with("list.txt:"));
        assert!(found("how much milk do I need").contains("some of its words") && found("how much milk do I need").contains("milk"));
        assert!(found("zebra crossing").starts_with("Nothing found"));
    }
}
