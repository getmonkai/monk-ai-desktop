// The bigger agent (owner, 2027-01-01): jobs in any program or site. The work loop runs in the window (src/agent/job.ts),
// which only hides when it is closed. Everything a job does goes through act() here: the gate decides, the step is saved
// before it runs, and a yes runs exactly what was shown.
pub mod apps;
pub mod commands;
pub mod db;
pub mod folder;
pub mod gate;
pub mod mcp;
pub mod site;
pub mod ways;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use db::{Db, Job, Step};
use gate::{Need, Seen};

const MAX_STEPS: i64 = 60;
const RESULT_MAX: usize = 12_000;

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
    // Must check again that the thing is still the one in args, because a yes can take a while.
    fn go(&self, action: &str, args: &Value, folder: Option<&Path>, stop: &dyn Fn() -> bool) -> Result<Did, String>;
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
            // The whole disk or the whole home folder would make "only in folders you picked" mean nothing.
            let real = f.canonicalize().map_err(|_| "That folder does not exist.".to_string())?;
            let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).and_then(|h| PathBuf::from(h).canonicalize().ok());
            if !real.is_dir() || home.is_some_and(|h| h.starts_with(&real)) {
                return Err("Pick a smaller folder, such as one project.".into());
            }
        }
        let id: String = crate::keys::new_key()[..8].iter().map(|b| format!("{b:02x}")).collect();
        let j = self.db().add(&id, goal, folders, max_steps.unwrap_or(MAX_STEPS).clamp(1, 500), plan, (self.now)())?;
        (self.tell)(&id);
        Ok(j)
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
        (self.tell)(id);
        Ok(())
    }

    pub fn finish(&self, id: &str, ok: bool, answer: &str) -> Result<(), String> {
        self.db().finish(id, if ok { "done" } else { "failed" }, &cut(answer), (self.now)())?;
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
        let id = self.db().add_step(job, action, &args, label, state, why, scope, now)?;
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
            args["path"] = json!(real);
            folder = Some(root.display().to_string());
        }
        let app = if ["app.", "apps.", "site."].iter().any(|p| action.starts_with(p)) { self.hands.facts(action, args)? } else { None };
        let closed = self.db().closed()?;
        let host = self.hands.host();
        Ok(gate::need(action, args, folder.as_deref(), app.as_ref().map(|(a, b)| (a.as_str(), b.as_str())), &Seen { tainted: j.tainted, changed: j.changed, host: &host, blocked: &closed }))
    }

    // The user's answer to a waiting step, from this computer or the phone.
    pub fn answer(&self, id: i64, yes: bool) -> Result<Step, String> {
        let s = self.db().step(id)?;
        let j = self.db().job(&s.job)?;
        let to = if yes { "started" } else { "refused" };
        if !self.db().move_step(id, "waiting", to, if yes { "" } else { "The user said no to this step." })? {
            return Err("That was already answered.".into());
        }
        self.db().set_state(&s.job, "working", (self.now)())?;
        if yes {
            if let Some(scope) = s.scope.as_deref().filter(|_| !j.tainted) {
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
        let db = self.db();
        match did {
            Ok(d) => {
                db.mark(&j.id, d.outside, d.changed)?;
                db.move_step(id, "started", "done", &cut(&d.text))?;
            }
            Err(e) => {
                // What a page or program said in an error is text from outside too.
                db.mark(&j.id, ["site.", "app.", "mcp.", "github."].iter().any(|p| s.action.starts_with(p)), false)?;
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
        let plan = match s.action.as_str() {
            "files.list" => return read(folder::list(&p)?),
            "files.search" => return read(folder::search(&p, t("query"))?),
            "files.read" => return read(folder::read(&p, n("from", 1), n("lines", 200).min(400))?),
            "files.write" => folder::plan_write(&p, t("text"))?,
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
            Ok(Did { text: "ok".into(), outside: action == "site.read", ..Default::default() })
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
        let st = s.a.answer(st.id, true).unwrap();
        assert_eq!((st.state.as_str(), st.undo), ("done", true));
        assert!(s.a.answer(st.id, true).is_err(), "one yes, one run");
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
        assert_eq!(s.a.answer(st.id, false).unwrap().state, "refused");
        let st = s.a.act(&j, "app.press", &json!({}), "").unwrap();
        s.a.stop(&j).unwrap();
        assert!(s.a.answer(st.id, true).is_err());
        assert_eq!(s.pressed.load(Ordering::SeqCst), 0);
        assert!(s.a.act(&j, "files.list", &json!({}), "").is_err());
    }

    #[test]
    fn outside_text_ends_earlier_permissions() {
        let s = set();
        let j = start(&s);
        let st = s.a.act(&j, "app.press", &json!({}), "").unwrap();
        s.a.answer(st.id, true).unwrap();
        assert_eq!(s.a.act(&j, "app.press", &json!({}), "").unwrap().state, "done");
        assert_eq!(s.a.act(&j, "site.read", &json!({}), "").unwrap().state, "done");
        assert_eq!(s.a.act(&j, "app.press", &json!({}), "").unwrap().state, "waiting");
    }

    #[test]
    fn a_button_that_changed_while_asking_is_not_pressed() {
        let s = set();
        let j = start(&s);
        let st = s.a.act(&j, "app.press", &json!({ "name": "the model says Bold" }), "").unwrap();
        assert_eq!(st.args["name"], "Bold");
        *s.button.lock().unwrap() = "Italic".into();
        assert_eq!(s.a.answer(st.id, true).unwrap().state, "failed");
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
}
